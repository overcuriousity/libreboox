#!/bin/sh
# A fake Google `adb` for the tests of assets/libreboox-setup.sh: a BOOX tablet emulated in the
# directory $FAKE_TABLET. Every call is logged to $FAKE_TABLET/log (one line, arguments joined by
# spaces). `adb shell <cmd>` runs <cmd> in a local sh with the tablet's tools (pm, dumpsys,
# settings, appops, content, getprop, df, svc, rm, sleep) replaced by the functions in
# fake-tablet.sh, so the step list's real device commands and quoting are exercised.
#
# Switches (files in $FAKE_TABLET): `crlf` ends every output line with CR LF (old adb, some hosts);
# `unplugged` makes every call fail as with no device; `pull-after` holds a text: the first shell
# command containing it runs, then the cable is "pulled" (no output, error, `unplugged`).
set -u
D=${FAKE_TABLET:?FAKE_TABLET is not set}
LIB=$(dirname "$0")/fake-tablet.sh
printf '%s\n' "$*" >>"$D/log"

gone() {
    echo 'adb: no devices/emulators found' >&2
    exit 1
}

case ${1:-} in
version)
    echo 'Android Debug Bridge version 1.0.41 (fake)'
    ;;
get-state)
    [ -e "$D/unplugged" ] && gone
    echo device
    ;;
push)
    [ -e "$D/unplugged" ] && gone
    mkdir -p "$D/tmp"
    cp "$2" "$D/tmp/${3##*/}" || exit 1
    echo "$2: 1 file pushed, 0 skipped."
    ;;
shell)
    shift
    [ -e "$D/unplugged" ] && gone
    cmd=$*
    pull=
    if [ -f "$D/pull-after" ] && [ -n "$(cat "$D/pull-after")" ]; then
        case $cmd in *"$(cat "$D/pull-after")"*) pull=1 ;; esac
    fi
    rc=0
    FAKE_TABLET=$D sh -c '. "$1"; eval "$2"' sh "$LIB" "$cmd" >"$D/out.$$" 2>"$D/err.$$" || rc=$?
    if [ -n "$pull" ]; then
        rm -f "$D/pull-after" "$D/out.$$" "$D/err.$$"
        : >"$D/unplugged"
        echo 'error: closed' >&2
        exit 1
    fi
    if [ -e "$D/rebooting" ]; then
        rm -f "$D/rebooting" "$D/out.$$" "$D/err.$$"
        echo 'error: closed' >&2
        exit 255
    fi
    if [ -e "$D/crlf" ]; then
        awk '{ printf "%s\r\n", $0 }' "$D/out.$$"
        awk '{ printf "%s\r\n", $0 }' "$D/err.$$" >&2
    else
        cat "$D/out.$$"
        cat "$D/err.$$" >&2
    fi
    rm -f "$D/out.$$" "$D/err.$$"
    exit "$rc"
    ;;
*)
    echo "adb: unknown command ${1:-}" >&2
    exit 1
    ;;
esac
