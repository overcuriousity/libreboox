#!/bin/sh
# libreboox-setup.sh: sets up a BOOX tablet for libreboox over USB, using Google's adb.
#
#   LIBREBOOX_SETUP_CODE=SETUPCODE sh libreboox-setup.sh URL [setup|update]
#   sh libreboox-setup.sh URL SETUPCODE [setup|update]
#
# URL is your libreboox (https://libreboox.example.org). The setup code comes from libreboox:
# Devices, Set up tablet; it is valid for 30 minutes. The first form keeps the code out of the
# process list. With two arguments the second is the mode when it is setup or update, else the
# setup code. To go back, use Unenroll in the libreboox app (the companion) on the tablet, then uninstall it.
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
# ---- small helpers ------------------------------------------------------------------------------

say() { printf '%s\n' "$*"; }

warn() { printf '%s\n' "$*" >&2; }

usage() {
    warn "Usage: LIBREBOOX_SETUP_CODE=SETUPCODE sh libreboox-setup.sh URL [setup|update]"
    warn "   or: sh libreboox-setup.sh URL SETUPCODE [setup|update]"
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
    warn "USB debugging is still on. Fix the problem, then run the same command again (it repeats every step;"
    warn "that does no harm), or turn USB debugging off on the tablet: Settings, Developer options."
    exit 1
}

is_mode() {
    case $1 in setup | update) return 0 ;; *) return 1 ;; esac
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

# ---- libreboox ----------------------------------------------------------------------------------

# http METHOD PATH OUT [BODY]: one request to libreboox. Sets HTTP_CODE (and $T/headers). Fails
# only when libreboox could not be reached at all.
http() {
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

# report BODYFILE: POST a report; the run stops when libreboox does not take it (204).
report() {
    http POST /api/v1/setup/report "$T/answer" "$1" ||
        fail_run "libreboox did not take the report: it cannot be reached. Nothing more was changed."
    # 204 only: a proxy or captive portal answering 200 has not passed the report on.
    [ "$HTTP_CODE" = 204 ] ||
        fail_run "libreboox did not take the report: $(error_of "$T/answer") (HTTP $HTTP_CODE). Nothing more was changed."
}

# The installationId member of a report, when it is known.
id_member() {
    [ -z "$INSTALL_ID" ] || printf '"installationId":"%s",' "$INSTALL_ID"
}

# ---- the tablet ---------------------------------------------------------------------------------

lost() {
    warn ""
    warn "The tablet is not connected any more. Plug the tablet in again and run the same command again:"
    warn "it repeats every step, which does no harm."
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
        if (NF != 4 || $1 != "libreboox-steps" || $2 != "2" || $3 != mode || !num($4)) bad = 1
        n = $4; next
    }
    {
        if (NF < 16 || !num($13) || !num($15)) { bad = 1; next }
        x = $15
        h = $(16 + 3 * x)
        if (!num(h) || NF != 15 + 3 * x + 1 + 2 * h) { bad = 1; next }
        for (i = 1; i <= NF; i++) if (!esc_ok($i)) bad = 1
    }
    END { exit (bad || NR != n + 1) ? 1 : 0 }' "$STEPS"
}

# fld N: field N of the current step, unescaped.
fld() {
    printf '%s\n' "$STEP_LINE" | awk -F'\t' -v n="$1" "$AWK_UN"'{ printf "%s", un($n) }'
}

# ---- one step -----------------------------------------------------------------------------------

# Action `provider`.
provider() {
    cmd="content call --uri content://$AUTHORITY --method $1"
    case $1 in '' | *[!a-z-]*) fail_run "The step list names a strange provider method." ;; esac
    xi=15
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
        esac
        cmd="$cmd --extra $(quote_extra "$k" "$t" "$v")"
        j=$((j + 1))
    done
    dev "$cmd" "$T/act"
}

# Action `install`: download, check the SHA-256 libreboox names, push, install.
install_app() {
    case $1 in companion) ;; *) fail_run "The step list names an unknown app." ;; esac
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

# Action `reboot`: the connection dropping is success. An adb error with the tablet still connected
# 10 s later means it did not restart (the browser runner fails then too): `why` says so.
reboot_tablet() {
    rc=0
    adb shell "$1" </dev/null >"$T/raw" 2>&1 || rc=$?
    strip_cr "$T/raw" >>"$T/all"
    [ "$rc" -ne 0 ] || return 0
    i=0
    while connected; do
        [ "$i" -lt 10 ] || {
            why="The tablet did not restart: $(tail -n 2 "$T/all" | clean)"
            return 0
        }
        sleep 1
        i=$((i + 1))
    done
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
    hi=$((16 + 3 * $(fld 15)))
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
    : >"$T/all"
    : >"$T/act"
    say ""
    say "[$STEP_NO/$STEP_COUNT] $title"

    # 2. The action.
    why=
    case $kind in
    shell) dev "$(fld 4)" "$T/act" ;;
    install) install_app "$(fld 4)" "$(fld 5)" ;;
    provider) provider "$(fld 4)" ;;
    reboot) reboot_tablet "$(fld 5)" ;;
    *) fail_run "The step list has an unknown kind of step: $kind." ;;
    esac

    # 3.-5. Done early, check, wait.
    ok=1
    done_if=$(fld 6)
    if [ -n "$why" ]; then
        ok=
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
    printf '{%s"step":%s,"ok":%s}' "$(id_member)" "$(json_str "$ID")" \
        "$([ -n "$ok" ] && echo true || echo false)" >"$T/body"
    if [ -z "$ok" ]; then
        # Best effort: the step's own failure is what the owner needs to see.
        http POST /api/v1/setup/report "$T/answer" "$T/body" || true
        [ -n "$why" ] || why=$(explain)
        fail_run "Step \"$title\" failed. $why"
    fi
    if [ "$kind" = reboot ]; then
        # The tablet restarts already: a report that does not arrive only leaves libreboox's list short.
        if ! http POST /api/v1/setup/report "$T/answer" "$T/body" || [ "$HTTP_CODE" != 204 ]; then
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
is_mode "$MODE" || usage "The mode is setup or update."
[ -n "$CODE" ] || usage "No setup code: give it in LIBREBOOX_SETUP_CODE or as the second argument."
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
if ! http GET "/api/v1/setup/steps?mode=$MODE&format=lines" "$STEPS"; then
    die "libreboox cannot be reached at $URL: $(clean <"$T/curl.err")"
else
    case $HTTP_CODE in
    200) ;;
    401) die "libreboox refused the setup code: it is wrong or older than 30 minutes. Press Create setup code again for a new one." ;;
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
update) say "Done: the companion (the libreboox app) is updated and the tablet restarts now." ;;
esac
say "After the restart the companion switches USB debugging off. If the libreboox app shows"
say "\"USB debugging is still on\", turn it off in Settings, Developer options."
if [ "$SIGNED_IN" = 0 ]; then
    say "The tablet did not sign in to libreboox within 5 minutes. Check that it is on Wi-Fi, then open"
    say "the libreboox app (the companion) on the tablet to see what it says."
fi
