# shellcheck shell=sh
# The tablet's tools for fake-adb.sh, as shell functions over the state in $FAKE_TABLET:
#   pkg/<package>          enabled=N of user 0 (file present = installed)
#   perm/<package>         granted permissions, one per line
#   set/<table>/<name>     a settings row: `NULL` or `=<value>` (no file = no row)
#   op/<package>/<op>      an app op's mode (no file = default)
#   stuck/<package>        `pm default-state`/`pm enable` change nothing for it
#   tmp/                   /data/local/tmp
#   id                     the companion's installation id
#   record                 the companion's copy of the setup record (exact text)
#   prov, connected, prov-fail, prov-idle, armed   the provisioning provider's state
#   model                  ro.product.model (default Go103_2)
#   calls                  every provider call: method, then key=value per extra (decoded)
# Output formats are the Go 10.3's (docs/research/2026-12-usb-setup-spike.md, task U3 report).

COMPANION=dev.overcuriousity.libreboox.companion
AUTHORITY=$COMPANION.provision

sleep() { :; }

getprop() {
    case $1 in
    ro.build.version.release) echo 15 ;;
    ro.build.version.sdk) echo 35 ;;
    ro.product.model) if [ -f "$FAKE_TABLET/model" ]; then cat "$FAKE_TABLET/model"; else echo Go103_2; fi ;;
    ro.build.display.id) echo 2026-12-05_02-14_4.3.1-rel_1204_e6f0bcd6f ;;
    esac
}

df() {
    echo 'Filesystem        1K-blocks    Used Available Use% Mounted on'
    echo '/dev/block/dm-49  51527612 4563132  46863956   9% /data/user/0'
}

rm() {
    for a; do
        case $a in /data/local/tmp/*) command rm -f "$FAKE_TABLET/tmp/${a##*/}" ;; esac
    done
}

last() {
    for a; do :; done
    printf '%s\n' "$a"
}

state_of() { cat "$FAKE_TABLET/pkg/$1"; }

pm() {
    D=$FAKE_TABLET
    case $1 in
    install)
        f=$(last "$@")
        if [ ! -f "$D/tmp/${f##*/}" ]; then
            echo "Error: Can't open file: $f (No such file or directory)" >&2
            return 0
        fi
        case ${f##*/} in
        libreboox-companion.apk) p=$COMPANION ;;
        libreboox-rethinkdns.apk) p=com.celzero.bravedns ;;
        *) p=unknown.app ;;
        esac
        # A fresh install is frozen by the BOOX launcher (S0 §1); an update is not.
        [ -e "$D/pkg/$p" ] || echo 3 >"$D/pkg/$p"
        echo Success
        ;;
    enable | disable-user | default-state)
        p=$(last "$@")
        if [ ! -e "$D/pkg/$p" ]; then
            echo "Exception occurred while executing '$1': java.lang.IllegalArgumentException: Unknown package: $p" >&2
            return 0
        fi
        case $1 in
        enable) n=1 s=enabled ;;
        disable-user) n=3 s=disabled-user ;;
        default-state) n=0 s=default ;;
        esac
        [ -e "$D/stuck/$p" ] && [ "$1" != disable-user ] || echo "$n" >"$D/pkg/$p"
        echo "Package $p new state: $s"
        ;;
    grant)
        # pm grant --user 0 <package> <permission>
        [ -e "$D/pkg/$4" ] || {
            echo 'Failure [package not found]'
            return 0
        }
        mkdir -p "$D/perm"
        echo "$5" >>"$D/perm/$4"
        ;;
    list)
        # pm list packages -e --user 0 <filter>
        f=$(last "$@")
        for x in "$D"/pkg/*; do
            [ -e "$x" ] || continue
            p=${x##*/}
            case $p in *"$f"*) ;; *) continue ;; esac
            case $(cat "$x") in 0 | 1) echo "package:$p" ;; esac
        done
        ;;
    esac
}

dumpsys() {
    D=$FAKE_TABLET
    p=$2
    [ -e "$D/pkg/$p" ] || return 0
    printf 'Packages:\n  Package [%s] (5f3a1b2):\n    install permissions:\n' "$p"
    if [ -f "$D/perm/$p" ]; then
        while read -r perm; do printf '      %s: granted=true\n' "$perm"; done <"$D/perm/$p"
        while read -r perm; do printf '      %s: granted=false, userId=10\n' "$perm"; done <"$D/perm/$p"
    fi
    printf '    User 0: ceDataInode=2503 deDataInode=1541 installed=true hidden=false suspended=false distractionFlags=0 stopped=false notLaunched=false enabled=%s instant=false virtual=false quarantined=false\n' "$(state_of "$p")"
    printf '    User 10: ceDataInode=8021 deDataInode=6278 installed=false hidden=false suspended=false distractionFlags=0 stopped=true notLaunched=true enabled=0 instant=false virtual=false quarantined=false\n'
    printf '    User 0:\n    User 10:\n'
}

settings() {
    f=$FAKE_TABLET/set/$2/$3
    case $1 in
    get)
        if [ -f "$f" ]; then
            v=$(cat "$f")
            case $v in NULL) echo null ;; *) printf '%s\n' "${v#=}" ;; esac
        else
            echo null
        fi
        ;;
    put)
        mkdir -p "${f%/*}"
        if [ "$4" = null ]; then echo NULL >"$f"; else printf '=%s\n' "$4" >"$f"; fi
        ;;
    delete)
        if [ -f "$f" ]; then
            command rm -f "$f"
            echo 'Deleted 1 rows'
        else
            echo 'Deleted 0 rows'
        fi
        ;;
    esac
}

appops() {
    D=$FAKE_TABLET
    verb=$1
    shift
    [ "$1" = --user ] && shift 2
    p=$1 op=$2
    if [ ! -e "$D/pkg/$p" ]; then
        echo "Error: No UID for $p in user 0"
        return 0
    fi
    f=$D/op/$p/$op
    case $verb in
    set)
        mkdir -p "${f%/*}"
        if [ "$3" = default ]; then command rm -f "$f"; else echo "$3" >"$f"; fi
        ;;
    get)
        if [ -f "$f" ]; then
            echo "$op: $(cat "$f")"
        else
            echo 'No operations.'
            echo 'Default mode: ignore'
        fi
        ;;
    esac
}

svc() {
    # svc power reboot: the connection drops; a pending finish switches adb off at the boot.
    : >"$FAKE_TABLET/rebooting"
    if [ -e "$FAKE_TABLET/armed" ]; then
        command rm -f "$FAKE_TABLET/armed"
        : >"$FAKE_TABLET/unplugged"
    fi
    echo 'rebooted' >>"$FAKE_TABLET/reboots"
}

# One `--extra key:type:value` binding as `content` reads it: `\:` is a colon, any other `:`
# separates. Prints key, type and value on three lines; fails like the tablet on a bad binding.
binding() {
    B=$1 awk 'BEGIN {
        s = ENVIRON["B"]; n = 0; cur = ""
        for (i = 1; i <= length(s); i++) {
            c = substr(s, i, 1)
            if (c == "\\" && substr(s, i + 1, 1) == ":") { cur = cur ":"; i++; continue }
            if (c == ":") { part[n++] = cur; cur = ""; continue }
            cur = cur c
        }
        part[n++] = cur
        if (n != 3) exit 1
        printf "%s\n%s\n%s", part[0], part[1], part[2]
    }'
}

provider_error() {
    echo "Error while accessing provider:$1" >&2
    echo "java.lang.IllegalStateException: Could not find provider: $1" >&2
    printf '\tat com.android.commands.content.Content%sCommand.execute(Content.java:519)\n' '$' >&2
}

content() {
    D=$FAKE_TABLET
    if [ "$1" = query ]; then
        # content query --uri content://settings/<table>/<name>
        t=${3#content://settings/}
        n=${t#*/} t=${t%%/*}
        f=$D/set/$t/$n
        if [ ! -f "$f" ]; then
            echo 'No result found.'
        else
            v=$(cat "$f")
            case $v in NULL) ;; *) v=${v#=} ;; esac
            echo "Row: 0 _id=370, name=$n, value=$v, is_preserved_in_restore=true"
        fi
        return 0
    fi
    shift
    uri=''
    method=''
    mkdir -p "$D/x"
    command rm -f "$D/x"/*
    while [ $# -gt 0 ]; do
        case $1 in
        --uri) uri=$2 ;;
        --method) method=$2 ;;
        --extra)
            if ! b=$(binding "$2"); then
                echo "[ERROR] Binding not well formed: $2"
                return 0
            fi
            k=$(printf '%s\n' "$b" | sed -n 1p)
            printf '%s' "$b" | sed 1,2d >"$D/x/$k"
            ;;
        *)
            echo "[ERROR] Unsupported argument: $1"
            return 0
            ;;
        esac
        shift 2
    done
    if [ "$uri" != "content://$AUTHORITY" ]; then
        provider_error "${uri#content://}"
        return 0
    fi
    case $(state_of "$COMPANION" 2>/dev/null) in
    0 | 1) ;;
    *)
        provider_error "$AUTHORITY"
        return 0
        ;;
    esac
    {
        printf '%s' "$method"
        for x in "$D"/x/*; do
            [ -e "$x" ] && printf ' %s=%s' "${x##*/}" "$(cat "$x")"
        done
        printf '\n'
    } >>"$D/calls"
    [ "$method" = finish ] || command rm -f "$D/armed"
    case $method in
    whoami)
        echo "Result: Bundle[{installationId=$(cat "$D/id"), ok=true}]"
        ;;
    provision)
        if [ -e "$D/connected" ]; then
            echo 'Result: Bundle[{reason=connected-already, ok=false, phase=active}]'
            return 0
        fi
        case $(cat "$D/x/url" 2>/dev/null) in
        https://*) ;;
        *)
            echo 'Result: Bundle[{reason=bad-url, ok=false}]'
            return 0
            ;;
        esac
        if [ ! -s "$D/x/code" ]; then
            echo 'Result: Bundle[{reason=missing-code, ok=false}]'
            return 0
        fi
        echo running >"$D/prov"
        echo 'Result: Bundle[{ok=started}]'
        ;;
    status)
        s=$(cat "$D/prov" 2>/dev/null || echo idle)
        if [ "$s" = running ]; then
            if [ -f "$D/prov-idle" ]; then
                # The companion's process died and lost its in-memory result.
                s=idle
            elif [ -f "$D/prov-fail" ]; then
                s=failed:$(cat "$D/prov-fail")
            else
                s=connected
                : >"$D/connected"
            fi
            echo "$s" >"$D/prov"
        fi
        [ -e "$D/connected" ] && s=connected
        echo "Result: Bundle[{ok=true, state=$s}]"
        ;;
    record-put)
        case $(cat "$D/x/record" 2>/dev/null) in
        '{'*'}')
            cp "$D/x/record" "$D/record"
            echo 'Result: Bundle[{ok=true}]'
            ;;
        *) echo 'Result: Bundle[{reason=bad-record, ok=false}]' ;;
        esac
        ;;
    record-get)
        if [ -f "$D/record" ]; then
            echo "Result: Bundle[{record=$(base64 <"$D/record" | tr -d '\n=' | tr '+/' '-_'), ok=true}]"
        else
            echo 'Result: Bundle[{reason=no-record, ok=false}]'
        fi
        ;;
    finish)
        : >"$D/armed"
        echo 'Result: Bundle[{ok=true}]'
        ;;
    *)
        echo 'Result: Bundle[{reason=unknown-method, ok=false}]'
        ;;
    esac
}
