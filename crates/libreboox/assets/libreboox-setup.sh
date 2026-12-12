#!/bin/sh
# libreboox-setup.sh: sets up a BOOX tablet for libreboox over USB, using Google's adb.
#
#   LIBREBOOX_SETUP_CODE=SETUPCODE sh libreboox-setup.sh URL [setup|update|undo]
#   sh libreboox-setup.sh URL SETUPCODE [setup|update|undo]
#   sh libreboox-setup.sh URL undo                      (no setup code: offline Undo)
#
# URL is your libreboox (https://libreboox.example.org). The setup code comes from libreboox:
# Devices, Set up tablet; it is valid for 30 minutes. The first form keeps the code out of the
# process list. With two arguments the second is the mode when it is setup, update or undo, else
# the setup code. Undo also works while libreboox cannot be reached: it then uses the tablet's copy
# of the setup record. Without a setup code, Undo does not contact libreboox at all and uses only
# the tablet's copy. Keep a copy of this script on your computer for that case.
#
# The script runs the step list libreboox serves and reports each step back. It needs adb (Google's
# Android SDK Platform-Tools), curl and the usual POSIX tools; it installs nothing on this computer
# and keeps its downloads in a temporary folder that it removes at the end.
#
# libreboox is an independent project, not affiliated with or endorsed by Onyx International.
# BOOX is a trademark of Onyx International.

set -eu
LC_ALL=C
export LC_ALL
umask 077

AUTHORITY=dev.overcuriousity.libreboox.companion.provision
TAB=$(printf '\t')
# The decoded tablet copy of the setup record must match this as a whole (setup::record::TABLET_PATTERN).
PATTERN='\{"version":1,"installationId":"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}","companion":(null|"[A-Za-z0-9._+() -]{0,100}"),"createdAt":[0-9]{1,15},"updatedAt":[0-9]{1,15},"entries":\[(\{"key":"(pkg:[A-Za-z0-9._]{1,200}|setting:(system|secure|global):[A-Za-z0-9._]{1,200}|appop:[A-Za-z0-9._]{1,200}:[A-Za-z0-9._]{1,200})","before":"[A-Za-z0-9._@+/:=-]{0,201}"\}(,\{"key":"(pkg:[A-Za-z0-9._]{1,200}|setting:(system|secure|global):[A-Za-z0-9._]{1,200}|appop:[A-Za-z0-9._]{1,200}:[A-Za-z0-9._]{1,200})","before":"[A-Za-z0-9._@+/:=-]{0,201}"\})*)?\],"steps":\[(\{"id":"[a-z0-9.-]{1,100}","ok":(true|false),"at":[0-9]{1,15}\}(,\{"id":"[a-z0-9.-]{1,100}","ok":(true|false),"at":[0-9]{1,15}\})*)?\]\}'

# The Undo step list as libreboox serves it (`lines`, `|` standing for TAB): used only when
# libreboox cannot be reached, so Undo still works from the tablet's copy of the record.
undo_lines() {
    tr '|' '\t' <<'EOF'
libreboox-steps|1|undo|5
whoami|Ask the companion for its installation id|provider|whoami||||contains|ok=true||||0|installationId|0|0|3|Could not find provider|libreboox Companion is not installed, or BOOX froze it. Run setup again.|SecurityException|The companion refused the call: it answers the USB shell only.|[ERROR]|The tablet did not understand the content call command.
restore|Restore what setup changed|restore|||||none|||||0||0|0|0
save-record|Keep a copy of the setup record on the tablet|provider|record-put||||contains|ok=true||||0||0|1|record|s|{record}|4|reason=record-too-large|The setup record is too large for the tablet's copy.|Could not find provider|libreboox Companion is not installed, or BOOX froze it. Run setup again.|SecurityException|The companion refused the call: it answers the USB shell only.|[ERROR]|The tablet did not understand the content call command.
finish|Have the companion switch USB debugging off after the restart|provider|finish||||contains|ok=true||||0||0|0|3|Could not find provider|libreboox Companion is not installed, or BOOX froze it. Run setup again.|SecurityException|The companion refused the call: it answers the USB shell only.|[ERROR]|The tablet did not understand the content call command.
reboot|Restart the tablet|reboot|nowait|svc power reboot|||none|||||0||0|0|0
EOF
}

# ---- small helpers ------------------------------------------------------------------------------

say() { printf '%s\n' "$*"; }

warn() { printf '%s\n' "$*" >&2; }

usage() {
    warn "Usage: LIBREBOOX_SETUP_CODE=SETUPCODE sh libreboox-setup.sh URL [setup|update|undo]"
    warn "   or: sh libreboox-setup.sh URL SETUPCODE [setup|update|undo]"
    warn "   or: sh libreboox-setup.sh URL undo   (no setup code: Undo from the tablet's copy only)"
    [ $# -eq 0 ] || warn "$*"
    exit 2
}

die() {
    warn "$*"
    exit 1
}

# After the tablet was touched: what went wrong, and that USB debugging is still on.
fail_run() {
    warn ""
    warn "$*"
    warn "USB debugging is still on. Fix the problem, then run the same command again (steps already done are"
    warn "recognised), or turn USB debugging off on the tablet: Settings, Developer options."
    exit 1
}

is_mode() {
    case $1 in setup | update | undo) return 0 ;; *) return 1 ;; esac
}

# Removes one trailing CR from every line (adb on some hosts ends lines with CR LF).
strip_cr() { awk '{ sub(/\r$/, ""); print }' "$@"; }

# A JSON string for any text: `\` and `"` escaped, control characters as spaces.
json_str() {
    LBX_S=$1 awk 'BEGIN {
        s = ENVIRON["LBX_S"]; o = ""
        for (i = 1; i <= length(s); i++) {
            c = substr(s, i, 1)
            if (c == "\\" || c == "\"") o = o "\\" c
            else if (c < " ") o = o " "
            else o = o c
        }
        printf "\"%s\"", o
    }'
}

# Drops control characters (all but TAB and LF) from text shown to the owner: tablet output and
# libreboox's messages never move the cursor or recolour the terminal.
clean() { tr -d '\000-\010\013-\037\177'; }

# The `error` sentence of a libreboox JSON answer.
error_of() { sed -n 's/.*"error":"\([^"]*\)".*/\1/p' "$1" | head -n 1 | clean; }

# One provider extra for the device shell (steps::quote_extra): every `:` in the value becomes
# `\:`, then every `'` in `key:type:value` becomes `'\''`, then the whole is wrapped in '…'.
quote_extra() {
    LBX_K=$1 LBX_T=$2 LBX_V=$3 LBX_Q="'" awk 'BEGIN {
        v = ENVIRON["LBX_V"]; q = ENVIRON["LBX_Q"]; e = ""
        for (i = 1; i <= length(v); i++) { c = substr(v, i, 1); e = e (c == ":" ? "\\:" : c) }
        raw = ENVIRON["LBX_K"] ":" ENVIRON["LBX_T"] ":" e; o = ""
        for (i = 1; i <= length(raw); i++) { c = substr(raw, i, 1); o = o (c == q ? q "\\" q q : c) }
        printf "%s%s%s", q, o, q
    }'
}

# A package, setting or app-op name of the record grammar: [A-Za-z0-9._]{1,200}.
is_name() {
    case $1 in '' | *[!A-Za-z0-9._]*) return 1 ;; esac
    [ ${#1} -le 200 ]
}

# A setting value of the record grammar: [A-Za-z0-9._@+/:-]{0,200}.
is_value() {
    case $1 in *[!A-Za-z0-9._@+/:-]*) return 1 ;; esac
    [ ${#1} -le 200 ]
}

# The undo command for a record entry (setup::record::undo_for, the runners' contract); fails
# for an entry outside the grammar. Never a command taken from the record.
# shellcheck disable=SC2016 # the $ belong to the device shell
undo_cmd() {
    k=$1 b=$2
    case $k in
    pkg:*)
        p=${k#pkg:}
        is_name "$p" || return 1
        case $b in
        0 | 1)
            if [ "$b" = 0 ]; then pm=default-state; else pm=enable; fi
            printf 'pm %s --user 0 %s >/dev/null; v=$(dumpsys package %s | grep '\''User 0:.*installed=true'\''); v=${v##*enabled=}; v=${v%%%% *}; case $v in %s) echo LBX_OK;; esac' \
                "$pm" "$p" "$p" "$b"
            ;;
        2 | 3 | 4 | absent) printf 'echo LBX_OK' ;;
        *) return 1 ;;
        esac
        ;;
    setting:*)
        r=${k#setting:}
        t=${r%%:*}
        n=${r#*:}
        [ "$r" != "$t" ] || return 1
        case $t in system | secure | global) ;; *) return 1 ;; esac
        is_name "$n" || return 1
        case $b in
        absent)
            printf 'settings delete %s %s >/dev/null; case $(settings get %s %s) in null) echo LBX_OK;; esac' "$t" "$n" "$t" "$n"
            ;;
        null)
            printf 'settings put %s %s null >/dev/null; case $(settings get %s %s) in null) echo LBX_OK;; esac' "$t" "$n" "$t" "$n"
            ;;
        =*)
            v=${b#=}
            is_value "$v" || return 1
            put=$v
            [ -n "$v" ] || put="''"
            printf 'settings put %s %s %s >/dev/null; case x$(settings get %s %s) in x%s) echo LBX_OK;; esac' \
                "$t" "$n" "$put" "$t" "$n" "$v"
            ;;
        *) return 1 ;;
        esac
        ;;
    appop:*)
        r=${k#appop:}
        p=${r%%:*}
        op=${r#*:}
        [ "$r" != "$p" ] || return 1
        is_name "$p" && is_name "$op" || return 1
        case $b in allow | ignore | deny | default | foreground | errored) ;; *) return 1 ;; esac
        extra=
        [ "$b" != default ] || extra="|*'No operations'*"
        printf 'appops set %s %s %s; o=$(appops get %s %s); case $o in *'\''%s: %s'\''*%s) echo LBX_OK;; esac' \
            "$p" "$op" "$b" "$p" "$op" "$op" "$b" "$extra"
        ;;
    *) return 1 ;;
    esac
}

# ---- libreboox ----------------------------------------------------------------------------------

# http METHOD PATH OUT [BODY]: one request to libreboox. Sets HTTP_CODE (and $T/headers). Fails
# only when libreboox could not be reached at all.
http() {
    # Offline Undo: once libreboox could not be reached, nothing more is sent to it.
    [ -z "$UNREACHABLE" ] || return 1
    tmo=60
    case $2 in /api/v1/setup/apk/*) tmo=900 ;; esac
    if [ $# -ge 4 ]; then
        HTTP_CODE=$(curl -sS --proto '=https,http' --connect-timeout 15 --max-time "$tmo" -H "@$T/auth" \
            -H 'Content-Type: application/json' --data-binary "@$4" -X "$1" \
            -D "$T/headers" -o "$3" -w '%{http_code}' "$URL$2" 2>"$T/curl.err") || return 1
    else
        HTTP_CODE=$(curl -sS --proto '=https,http' --connect-timeout 15 --max-time "$tmo" -H "@$T/auth" \
            -X "$1" -D "$T/headers" -o "$3" -w '%{http_code}' "$URL$2" 2>"$T/curl.err") || return 1
    fi
}

# Undo goes on without libreboox; Setup and Update stop.
missed() {
    if [ "$MODE" = undo ]; then
        [ -n "$MISSED" ] || warn "  libreboox could not be told ($1). Undo goes on; libreboox is not updated."
        MISSED=1
        return 0
    fi
    fail_run "libreboox did not take the report: $1. Nothing more was changed."
}

# record_of ANSWER: the record of a 200 report answer (`{"record":…}`), `null`, or failure.
record_of() {
    case $(cat "$1") in '{"record":'*'}') ;; *) return 1 ;; esac
    sed -e 's/^{"record"://' -e 's/}$//' "$1"
}

# report BODYFILE: POST a report. On 200 the answer's record becomes the latest record.
report() {
    if ! http POST /api/v1/setup/report "$T/answer" "$1"; then
        [ "$MODE" != undo ] || UNREACHABLE=1
        missed "it cannot be reached"
        return 0
    fi
    if [ "$HTTP_CODE" != 200 ]; then
        missed "$(error_of "$T/answer") (HTTP $HTTP_CODE)"
        return 0
    fi
    if ! rec=$(record_of "$T/answer"); then
        missed "its answer is not a setup record"
        return 0
    fi
    [ "$rec" = null ] || printf '%s' "$rec" >"$T/record"
}

# is_record FILE: a record as libreboox hands it out (canonical, version 1).
is_record() {
    case $(cat "$1") in '{"version":1,"installationId":"'*'}') return 0 ;; *) return 1 ;; esac
}

# The installationId member of a report, when it is known.
id_member() {
    [ -z "$INSTALL_ID" ] || printf '"installationId":"%s",' "$INSTALL_ID"
}

# The latest record for {record}: the last report answer, else libreboox's (GET record), else in
# Undo the tablet's accepted copy. Fails when there is none at all.
current_record() {
    [ -s "$T/record" ] && return 0
    if [ -n "$INSTALL_ID" ] && http GET "/api/v1/setup/record/$INSTALL_ID" "$T/got" && [ "$HTTP_CODE" = 200 ] &&
        is_record "$T/got"; then
        cp "$T/got" "$T/record"
        return 0
    fi
    if [ -s "$T/tablet.json" ]; then
        cp "$T/tablet.json" "$T/record"
        return 0
    fi
    return 1
}

# ---- the tablet ---------------------------------------------------------------------------------

lost() {
    warn ""
    warn "The tablet is not connected any more. Plug the tablet in again and run the same command again:"
    warn "steps already done are recognised, and libreboox keeps what was recorded so far."
    warn "USB debugging is still on."
    exit 1
}

connected() { [ "$(adb get-state 2>/dev/null </dev/null)" = device ]; }

# dev CMD OUT: runs CMD in the tablet's shell. Its stdout (CR removed) goes to OUT; stdout and
# stderr are added to $T/all (every output of the step). LBX_INFO lines are shown.
dev() {
    rc=0
    adb shell "$1" </dev/null >"$T/raw" 2>"$T/rawerr" || rc=$?
    strip_cr "$T/raw" >"$2"
    strip_cr "$T/rawerr" >"$T/err"
    cat "$2" "$T/err" >>"$T/all"
    awk 'index($0, "LBX_INFO ") == 1 { print "  " substr($0, 10) }' "$2" "$T/err" | clean
    if [ "$rc" -ne 0 ] && ! connected; then lost; fi
    return 0
}

# ---- the step list ------------------------------------------------------------------------------

AWK_UN='function un(s,   o, i, c, d) {
    o = ""
    for (i = 1; i <= length(s); i++) {
        c = substr(s, i, 1)
        if (c == "\\") { i++; d = substr(s, i, 1); c = (d == "t") ? "\t" : (d == "n") ? "\n" : (d == "r") ? "\r" : d }
        o = o c
    }
    return o
}'

# Checks the whole list: header, line count, field counts, escapes.
valid_list() {
    awk -F'\t' -v mode="$MODE" '
    function esc_ok(s,   i, c) {
        for (i = 1; i <= length(s); i++) {
            if (substr(s, i, 1) != "\\") continue
            c = substr(s, i + 1, 1)
            if (c != "\\" && c != "t" && c != "n" && c != "r") return 0
            i++
        }
        return 1
    }
    function num(s) { return s ~ /^[0-9]+$/ }
    NR == 1 {
        if (NF != 4 || $1 != "libreboox-steps" || $2 != "1" || $3 != mode || !num($4)) bad = 1
        n = $4; next
    }
    {
        if (NF < 17 || !num($13) || !num($15)) { bad = 1; next }
        r = $15; x = $(16 + 2 * r)
        if (!num(x)) { bad = 1; next }
        h = $(17 + 2 * r + 3 * x)
        if (!num(h) || NF != 15 + 2 * r + 1 + 3 * x + 1 + 2 * h) { bad = 1; next }
        for (i = 1; i <= NF; i++) if (!esc_ok($i)) bad = 1
    }
    END { exit (bad || NR != n + 1) ? 1 : 0 }' "$STEPS"
}

# fld N: field N of the current step, unescaped.
fld() {
    printf '%s\n' "$STEP_LINE" | awk -F'\t' -v n="$1" "$AWK_UN"'{ printf "%s", un($n) }'
}

# ---- one step -----------------------------------------------------------------------------------

# Step 1: the before values, reported to libreboox and put on the tablet before anything changes.
record_before() {
    [ -n "$INSTALL_ID" ] || fail_run "Step \"$ID\" records before values, but the companion's installation id is unknown."
    members=
    j=0
    while [ "$j" -lt "$NR_RECORDS" ]; do
        key=$(fld $((16 + 2 * j)))
        dev "$(fld $((17 + 2 * j)))" "$T/probe"
        val=$(cat "$T/probe")
        members="$members${members:+,}$(json_str "$key"):$(json_str "$val")"
        j=$((j + 1))
    done
    printf '{%s"step":%s,"before":{%s}}' "$(id_member)" "$(json_str "$ID")" "$members" >"$T/body"
    if ! http POST /api/v1/setup/report "$T/answer" "$T/body"; then
        fail_run "libreboox cannot be reached, so the step's before values could not be recorded. Nothing was changed."
    fi
    [ "$HTTP_CODE" = 200 ] ||
        fail_run "libreboox refused the before values: $(error_of "$T/answer") Nothing was changed."
    rec=$(record_of "$T/answer") && [ "$rec" != null ] ||
        fail_run "libreboox kept no record of the before values. Nothing was changed."
    printf '%s' "$rec" >"$T/record"
    dev "content call --uri content://$AUTHORITY --method record-put --extra $(quote_extra record s "$rec")" "$T/put"
    grep -Fq 'ok=true' "$T/put" ||
        fail_run "The tablet did not keep the setup record: $(tail -n 3 "$T/all" | clean) Nothing was changed."
}

# Action `provider`. Returns 2 when the step is skipped (no record for {record}).
provider() {
    cmd="content call --uri content://$AUTHORITY --method $1"
    case $1 in '' | *[!a-z-]*) fail_run "The step list names a strange provider method." ;; esac
    xi=$((16 + 2 * NR_RECORDS))
    nx=$(fld "$xi")
    j=0
    while [ "$j" -lt "$nx" ]; do
        k=$(fld $((xi + 1 + 3 * j)))
        t=$(fld $((xi + 2 + 3 * j)))
        v=$(fld $((xi + 3 + 3 * j)))
        case $v in
        '{enroll-code}')
            : >"$T/empty"
            if ! http POST /api/v1/setup/enroll-code "$T/enroll" "$T/empty"; then
                fail_run "libreboox cannot be reached for an enrollment code."
            fi
            [ "$HTTP_CODE" = 200 ] || fail_run "libreboox gave no enrollment code: $(error_of "$T/enroll")"
            v=$(sed -n 's/.*"code":"\([A-Za-z0-9]*\)".*/\1/p' "$T/enroll")
            [ -n "$v" ] || fail_run "libreboox gave no enrollment code."
            ;;
        '{record}')
            if ! current_record; then
                say "  Skipped: there is no setup record to keep on the tablet."
                return 2
            fi
            v=$(cat "$T/record")
            ;;
        esac
        cmd="$cmd --extra $(quote_extra "$k" "$t" "$v")"
        j=$((j + 1))
    done
    dev "$cmd" "$T/act"
}

# Action `install`: download, check the SHA-256 libreboox names, push, install.
install_app() {
    case $1 in companion | rethinkdns) ;; *) fail_run "The step list names an unknown app." ;; esac
    apk=$T/$1.apk
    http GET "/api/v1/setup/apk/$1" "$apk" || fail_run "libreboox cannot be reached to download the APK."
    [ "$HTTP_CODE" = 200 ] || fail_run "libreboox did not hand out the APK: $(error_of "$apk")"
    want=$(awk 'tolower($1) == "x-libreboox-sha256:" { print tolower($2) }' "$T/headers" | tr -d '\r' | tail -n 1)
    got=$(sha256 "$apk")
    [ -n "$want" ] && [ "$want" = "$got" ] ||
        fail_run "The downloaded APK does not match the SHA-256 libreboox names for it. Nothing was installed."
    if ! adb push "$apk" "/data/local/tmp/libreboox-$1.apk" </dev/null >"$T/push" 2>&1; then
        cat "$T/push" >>"$T/all"
        connected || lost
        fail_run "adb could not copy the APK to the tablet: $(tail -n 2 "$T/push" | clean)"
    fi
    dev "$2" "$T/act"
}

# base64url without padding (record-get) to bytes, on Linux and macOS.
b64url_decode() {
    b=$(printf '%s' "$1" | tr '_-' '/+')
    case $((${#b} % 4)) in
    0) ;;
    2) b="$b==" ;;
    3) b="$b=" ;;
    *) return 1 ;;
    esac
    if command -v openssl >/dev/null 2>&1 && printf '%s\n' "$b" | openssl base64 -d -A >"$2" 2>/dev/null; then
        return 0
    fi
    printf '%s\n' "$b" | base64 -d >"$2" 2>/dev/null && return 0
    printf '%s\n' "$b" | base64 -D >"$2" 2>/dev/null
}

# The entries of a canonical record as `key<TAB>before` lines, in record order.
entries_of() {
    awk '{
        s = $0; i = index(s, "\"entries\":["); if (!i) exit
        s = substr(s, i + 11); j = index(s, "],\"steps\":"); if (j) s = substr(s, 1, j - 1)
        while (match(s, /[{]"key":"[^"]*","before":"[^"]*"[}]/)) {
            e = substr(s, RSTART + 8, RLENGTH - 10)
            k = substr(e, 1, index(e, "\"") - 1)
            b = substr(e, index(e, "\",\"before\":\"") + 12)
            print k "\t" b
            s = substr(s, RSTART + RLENGTH)
        }
    }' "$1"
}

# Reads the tablet's copy (record-get output in $1) into $T/tablet.json; fails with $WHY.
tablet_copy() {
    WHY=
    if ! grep -Fq 'ok=true' "$1"; then
        if grep -Fq 'reason=no-record' "$1"; then WHY="the tablet has none"; else WHY="the companion did not hand it out"; fi
        return 1
    fi
    enc=$(awk '{ i = index($0, "record="); if (i) { s = substr($0, i + 7); if (match(s, /[,}]/)) s = substr(s, 1, RSTART - 1); print s; exit } }' "$1")
    case $enc in '' | *[!A-Za-z0-9_-]*) WHY="it is not base64url" && return 1 ;; esac
    b64url_decode "$enc" "$T/decoded" || { WHY="it does not decode" && return 1; }
    # One line only (grep matches per line), no NUL, the whole text matching the pattern.
    [ "$(wc -l <"$T/decoded" | tr -d ' ')" = 0 ] || { WHY="it is not a single line" && return 1; }
    [ "$(tr -d '\000' <"$T/decoded" | wc -c | tr -d ' ')" = "$(wc -c <"$T/decoded" | tr -d ' ')" ] ||
        { WHY="it holds a NUL byte" && return 1; }
    grep -Exq -e "$PATTERN" "$T/decoded" || { WHY="it is not a setup record in libreboox's form" && return 1; }
    [ -z "$(entries_of "$T/decoded" | cut -f1 | sort | uniq -d)" ] || { WHY="it names a key twice" && return 1; }
    cid=$(sed -n 's/^{"version":1,"installationId":"\([0-9a-f-]*\)".*/\1/p' "$T/decoded")
    [ "$cid" = "$INSTALL_ID" ] || { WHY="it belongs to another installation" && return 1; }
    cp "$T/decoded" "$T/tablet.json"
}

FAILED_KEYS=
# Action `restore` (setup::record::restore_plan is the reference). Sets RESTORE_OK, FAILED_KEYS, RESTORE_WHY.
restore() {
    RESTORE_OK=
    RESTORE_WHY=
    [ -n "$INSTALL_ID" ] || {
        RESTORE_WHY="The companion's installation id is unknown."
        return 0
    }
    : >"$T/srv.e"
    : >"$T/tab.e"
    have=
    # 1. libreboox's copy (404 or unreachable: none) and the tablet's.
    srv=
    if http GET "/api/v1/setup/record/$INSTALL_ID" "$T/srv.json"; then
        case $HTTP_CODE in
        200)
            if is_record "$T/srv.json"; then
                entries_of "$T/srv.json" >"$T/srv.e"
                have=1
                srv=1
            else
                say "  libreboox's answer is not a setup record."
            fi
            ;;
        404) say "  libreboox has no setup record for this tablet." ;;
        *) say "  libreboox did not hand out its setup record: $(error_of "$T/srv.json")" ;;
        esac
    elif [ -z "$UNREACHABLE" ]; then
        say "  libreboox cannot be reached: using the tablet's copy of the setup record."
        UNREACHABLE=1
        MISSED=1
    fi
    dev "content call --uri content://$AUTHORITY --method record-get" "$T/rg"
    rm -f "$T/tablet.json"
    if tablet_copy "$T/rg"; then
        entries_of "$T/tablet.json" >"$T/tab.e"
        have=1
    elif [ "$WHY" = "the tablet has none" ]; then
        say "  The tablet has no copy of the setup record."
    elif [ -n "$srv" ]; then
        say "  The tablet's copy of the setup record is ignored ($WHY); using libreboox's."
    else
        say "  The tablet's copy of the setup record is ignored ($WHY)."
    fi
    # 2. Neither copy.
    [ -n "$have" ] || {
        RESTORE_WHY="There is nothing to undo: neither libreboox nor the tablet has a setup record."
        return 0
    }
    # 3. Merge: libreboox's in record order (the tablet's value wins), then tablet-only keys sorted.
    awk -F'\t' -v t="$T/tab.e" 'BEGIN { while ((getline l < t) > 0) { split(l, a, "\t"); tab[a[1]] = a[2] } }
        { print $1 "\t" (($1 in tab) ? tab[$1] : $2) }' "$T/srv.e" >"$T/plan"
    awk -F'\t' -v s="$T/srv.e" 'BEGIN { while ((getline l < s) > 0) { split(l, a, "\t"); have[a[1]] = 1 } }
        !($1 in have)' "$T/tab.e" | sort >>"$T/plan"
    # 4. Every entry in the grammar, or nothing runs.
    while IFS=$TAB read -r k b; do
        undo_cmd "$k" "$b" >/dev/null || {
            RESTORE_WHY="The setup record holds an entry that cannot be undone: $k. Nothing was changed."
            return 0
        }
    done <"$T/plan"
    # 5. Run every undo, in order, past a failed one.
    FAILED_KEYS=
    while IFS=$TAB read -r k b; do
        say "  Restoring $k"
        dev "$(undo_cmd "$k" "$b")" "$T/undo"
        grep -Fxq LBX_OK "$T/undo" || FAILED_KEYS="$FAILED_KEYS${FAILED_KEYS:+ }$k"
    done <"$T/plan"
    if [ -n "$FAILED_KEYS" ]; then
        RESTORE_WHY="These could not be restored: $FAILED_KEYS."
    else
        RESTORE_OK=1
    fi
}

# Action `guard` (Setup, Update): stop before any change when the tablet holds a record with
# entries that libreboox does not have. Sets GUARD_WHY when the step fails.
guard() {
    GUARD_WHY=
    [ -n "$INSTALL_ID" ] || {
        GUARD_WHY="The companion's installation id is unknown."
        return 0
    }
    dev "content call --uri content://$AUTHORITY --method record-get" "$T/rg"
    rm -f "$T/tablet.json"
    if ! tablet_copy "$T/rg" || [ -z "$(entries_of "$T/tablet.json")" ]; then
        rm -f "$T/tablet.json"
        return 0
    fi
    rm -f "$T/tablet.json"
    if ! http GET "/api/v1/setup/record/$INSTALL_ID" "$T/srv.json"; then
        GUARD_WHY="libreboox did not hand out its setup record (it cannot be reached), so the tablet's copy could not be compared. Nothing was changed."
        return 0
    fi
    case $HTTP_CODE in
    200) ;;
    404) GUARD_WHY="This tablet holds a setup record libreboox doesn't have. Run Undo first, then set up again." ;;
    *) GUARD_WHY="libreboox did not hand out its setup record (HTTP $HTTP_CODE), so the tablet's copy could not be compared. Nothing was changed." ;;
    esac
}

# Action `reboot`: the connection dropping is success.
reboot_tablet() {
    adb shell "$1" </dev/null >"$T/raw" 2>&1 || true
}

# After the reboot's report: wait for the sign-in (every 5 s, up to 5 minutes).
wait_sign_in() {
    [ -n "$INSTALL_ID" ] || return 0
    say "  Waiting for the tablet to sign in to libreboox (up to 5 minutes)..."
    start=$(date +%s)
    n=0
    while :; do
        if http GET "/api/v1/setup/signed-in/$INSTALL_ID" "$T/si" && [ "$HTTP_CODE" = 200 ] &&
            grep -Fq '"signedIn":true' "$T/si"; then
            say "  Tablet signed in."
            SIGNED_IN=1
            return 0
        fi
        n=$((n + 1))
        [ "$n" -lt 60 ] && [ $(($(date +%s) - start)) -lt 300 ] || break
        sleep 5
    done
    SIGNED_IN=0
}

# The `say` of the first hint found in the step's output, else its last lines.
explain() {
    hi=$((17 + 2 * NR_RECORDS + 3 * $(fld $((16 + 2 * NR_RECORDS)))))
    nh=$(fld "$hi")
    j=0
    while [ "$j" -lt "$nh" ]; do
        c=$(fld $((hi + 1 + 2 * j)))
        if [ -z "$c" ] || grep -Fq -e "$c" "$T/all"; then
            fld $((hi + 2 + 2 * j)) | clean
            return 0
        fi
        j=$((j + 1))
    done
    if [ -s "$T/all" ]; then
        printf 'The tablet answered:\n'
        tail -n 5 "$T/all" | clean
    else
        printf 'The step did not pass its check.'
    fi
}

run_step() {
    ID=$(fld 1)
    title=$(fld 2)
    kind=$(fld 3)
    NR_RECORDS=$(fld 15)
    : >"$T/all"
    : >"$T/act"
    say ""
    say "[$STEP_NO/$STEP_COUNT] $title"
    [ "$NR_RECORDS" -eq 0 ] || record_before

    # 2. The action.
    why=
    case $kind in
    shell) dev "$(fld 4)" "$T/act" ;;
    install) install_app "$(fld 4)" "$(fld 5)" ;;
    provider)
        prc=0
        provider "$(fld 4)" || prc=$?
        [ "$prc" -ne 2 ] || return 0
        ;;
    reboot) reboot_tablet "$(fld 5)" ;;
    restore)
        restore
        why=$RESTORE_WHY
        ;;
    guard)
        guard
        why=$GUARD_WHY
        ;;
    *) fail_run "The step list has an unknown kind of step: $kind." ;;
    esac

    # 3.-5. Done early, check, wait.
    ok=1
    done_if=$(fld 6)
    if [ "$kind" = restore ]; then
        [ -n "$RESTORE_OK" ] || ok=
    elif [ "$kind" = guard ]; then
        [ -z "$GUARD_WHY" ] || ok=
    elif [ -n "$done_if" ] && grep -Fq -e "$done_if" "$T/act"; then
        say "  Already done."
    else
        expect=$(fld 8)
        if [ "$expect" != none ]; then
            ccmd=$(fld 7)
            if [ -n "$ccmd" ]; then dev "$ccmd" "$T/check"; else cp "$T/act" "$T/check"; fi
            value=$(fld 9)
            case $expect in
            line) grep -Fxq -e "$value" "$T/check" || ok= ;;
            contains) grep -Fq -e "$value" "$T/check" || ok= ;;
            *) fail_run "The step list has an unknown check: $expect." ;;
            esac
        fi
        wcmd=$(fld 10)
        if [ -n "$ok" ] && [ -n "$wcmd" ]; then
            until_=$(fld 11)
            fld 12 >"$T/fail"
            tmo=$(fld 13)
            start=$(date +%s)
            n=0
            ok=
            while :; do
                dev "$wcmd" "$T/wait"
                if grep -Fq -e "$until_" "$T/wait"; then
                    ok=1
                    break
                fi
                grep -Fq -f "$T/fail" "$T/wait" && break
                n=$((n + 1))
                [ "$n" -lt "$tmo" ] && [ $(($(date +%s) - start)) -lt "$tmo" ] || break
                sleep 1
            done
        fi
    fi

    # 6. Capture.
    cap=$(fld 14)
    if [ -n "$ok" ] && [ -n "$cap" ]; then
        got=$(awk -v k="$cap=" '{ i = index($0, k); if (i) { s = substr($0, i + length(k)); if (match(s, /[,} \t]/)) s = substr(s, 1, RSTART - 1); print s; exit } }' "$T/act")
        if [ "$cap" = installationId ]; then
            if printf '%s\n' "$got" | grep -Exq '[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}'; then
                INSTALL_ID=$got
            else
                ok=
            fi
        fi
    fi

    # 7. Report.
    if [ "$kind" = restore ]; then
        failed=
        for k in $FAILED_KEYS; do failed="$failed${failed:+,}$(json_str "$k")"; done
        printf '{%s"step":%s,"ok":%s,"failed":[%s]}' "$(id_member)" "$(json_str "$ID")" \
            "$([ -n "$ok" ] && echo true || echo false)" "$failed" >"$T/body"
    else
        printf '{%s"step":%s,"ok":%s}' "$(id_member)" "$(json_str "$ID")" \
            "$([ -n "$ok" ] && echo true || echo false)" >"$T/body"
    fi
    if [ -z "$ok" ]; then
        # Best effort: the step's own failure is what the owner needs to see.
        if http POST /api/v1/setup/report "$T/answer" "$T/body" && [ "$HTTP_CODE" = 200 ]; then :; else MISSED=1; fi
        [ -n "$why" ] || why=$(explain)
        fail_run "Step \"$title\" failed. $why"
    fi
    if [ "$kind" = reboot ]; then
        # The tablet restarts already: a report that does not arrive only leaves libreboox's list short.
        if ! http POST /api/v1/setup/report "$T/answer" "$T/body" || [ "$HTTP_CODE" != 200 ]; then
            warn "  libreboox did not take the last report; the tablet is set up anyway."
        fi
        [ "$(fld 4)" != wait ] || wait_sign_in
    else
        report "$T/body"
    fi
    say "  Done."
}

# Library mode for the tests: define the functions above, run nothing.
[ -z "${LIBREBOOX_SETUP_LIB:-}" ] || return 0 2>/dev/null || exit 0

# ---- main: arguments and tools ---------------------------------------------------------------

[ $# -ge 1 ] && [ $# -le 3 ] || usage
URL=${1%/}
MODE=setup
CODE=
case $# in
1) CODE=${LIBREBOOX_SETUP_CODE:-} ;;
2)
    if is_mode "$2"; then
        CODE=${LIBREBOOX_SETUP_CODE:-}
        MODE=$2
    else
        CODE=$2
    fi
    ;;
3)
    CODE=$2
    MODE=$3
    ;;
esac
# Read once; no child process (adb, curl, …) gets it through the environment.
unset LIBREBOOX_SETUP_CODE
is_mode "$MODE" || usage "The mode is setup, update or undo."
# Undo without a setup code: offline, from the tablet's copy only (libreboox is not contacted).
OFFLINE=
if [ -z "$CODE" ]; then
    [ "$MODE" = undo ] || usage "No setup code: give it in LIBREBOOX_SETUP_CODE or as the second argument."
    OFFLINE=1
fi
case $CODE in *[!A-Za-z0-9_-]*) usage "That is not a setup code: copy it again from libreboox." ;; esac
[ ${#CODE} -le 128 ] || usage "That is not a setup code: copy it again from libreboox."
case $URL in
https://*) ;;
http://localhost | http://localhost:* | http://127.0.0.1 | http://127.0.0.1:*) ;;
*) usage "URL is your libreboox's https address, such as https://libreboox.example.org." ;;
esac
case ${URL#*://} in
'' | *[!A-Za-z0-9.:-]*) usage "URL is your libreboox's https address without a path, such as https://libreboox.example.org." ;;
esac

command -v adb >/dev/null 2>&1 ||
    die "adb was not found. Install Google's Android SDK Platform-Tools
(https://developer.android.com/tools/releases/platform-tools), put its folder on your PATH, then run this again."
command -v curl >/dev/null 2>&1 || die "curl was not found. Install curl, then run this again."
for tool in awk sed grep tr mktemp; do
    command -v "$tool" >/dev/null 2>&1 || die "$tool was not found."
done
if command -v sha256sum >/dev/null 2>&1; then
    sha256() { sha256sum "$1" | awk '{ print $1 }'; }
elif command -v shasum >/dev/null 2>&1; then
    sha256() { shasum -a 256 "$1" | awk '{ print $1 }'; }
elif command -v openssl >/dev/null 2>&1; then
    sha256() { openssl dgst -sha256 -r "$1" | awk '{ print $1 }'; }
else
    die "No SHA-256 tool was found (sha256sum, shasum or openssl)."
fi

UNREACHABLE=
MISSED=
T=$(mktemp -d "${TMPDIR:-/tmp}/libreboox-setup.XXXXXX")
trap 'rm -rf "$T"' EXIT
trap 'warn ""; warn "Stopped. USB debugging is still on."; exit 130' INT
trap 'exit 143' TERM
trap 'exit 129' HUP
# The setup code goes to libreboox only, as a header read from this file (never in ps, never to adb).
printf 'Authorization: Setup %s\n' "$CODE" >"$T/auth"

# ---- main: the run ----------------------------------------------------------------------------

say "libreboox: $MODE over USB, with $URL"
STEPS=$T/steps
if [ -n "$OFFLINE" ]; then
    say "No setup code: Undo uses only the tablet's copy of the setup record and does not contact libreboox."
    MISSED=1
    UNREACHABLE=1
    undo_lines >"$STEPS"
elif ! http GET "/api/v1/setup/steps?mode=$MODE&format=lines" "$STEPS"; then
    if [ "$MODE" != undo ]; then
        die "libreboox cannot be reached at $URL: $(clean <"$T/curl.err")"
    fi
    say "libreboox cannot be reached: Undo uses the tablet's copy of the setup record, and libreboox is not updated."
    MISSED=1
    undo_lines >"$STEPS"
    UNREACHABLE=1
else
    case $HTTP_CODE in
    200) ;;
    401) die "libreboox refused the setup code: it is wrong or older than 30 minutes. Press Set up tablet again for a new one." ;;
    *) die "libreboox did not hand out the step list: $(error_of "$STEPS") (HTTP $HTTP_CODE)" ;;
    esac
fi
valid_list || die "The step list from libreboox is not in the expected form. Update this script from libreboox (Set up tablet)."
STEP_COUNT=$(awk -F'\t' 'NR == 1 { print $4 }' "$STEPS")

state=$(adb get-state 2>"$T/adb.err" </dev/null) || state=
if [ "$state" != device ]; then
    case $(cat "$T/adb.err") in
    *unauthorized*) die "The tablet has not allowed this computer yet: confirm \"Allow USB debugging\" on the tablet, then run this again." ;;
    *"more than one"*) die "More than one Android device is connected. Unplug the others, or set ANDROID_SERIAL to the tablet's serial (adb devices)." ;;
    *) die "No tablet found. Connect it with a USB cable and turn on USB debugging (Settings, Developer options), then run this again." ;;
    esac
fi

INSTALL_ID=
SIGNED_IN=
STEP_NO=1
while [ "$STEP_NO" -le "$STEP_COUNT" ]; do
    STEP_LINE=$(awk -v n=$((STEP_NO + 1)) 'NR == n' "$STEPS")
    run_step
    STEP_NO=$((STEP_NO + 1))
done

say ""
case $MODE in
setup) say "Done: the tablet is set up and restarts now." ;;
update) say "Done: libreboox Companion is updated and the tablet restarts now." ;;
undo) say "Done: what setup changed is restored and the tablet restarts now." ;;
esac
say "After the restart libreboox Companion switches USB debugging off. If the companion shows"
say "\"USB debugging is still on\", turn it off in Settings, Developer options."
if [ "$SIGNED_IN" = 0 ]; then
    say "The tablet did not sign in to libreboox within 5 minutes. Check that it is on Wi-Fi, then open"
    say "libreboox Companion on the tablet to see what it says."
fi
if [ -n "$OFFLINE" ]; then
    say "libreboox was not contacted, so it was not updated: it still lists this tablet's setup."
    say "Run undo again with a setup code once libreboox is reachable to bring it up to date."
elif [ -n "$MISSED" ]; then
    say "libreboox could not be reached, so it was not updated: it still lists this tablet's setup."
    [ -z "$UNREACHABLE" ] || say "Run undo again once libreboox is reachable to bring it up to date."
fi
