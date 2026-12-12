#!/bin/sh
# Checks the command-line runner crates/libreboox/assets/libreboox-setup.sh: shellcheck on it and on
# the fake adb, then its tests (crates/libreboox/tests/setup_script.rs: the real libreboox on a
# loopback port, a fake adb that emulates the tablet). The tests also run in `cargo test`.
#
#   sh scripts/test-setup-sh.sh
#   LIBREBOOX_TEST_SH=/path/to/other-sh sh scripts/test-setup-sh.sh   # run the script with another sh
set -eu
cd "$(dirname "$0")/.."
command -v shellcheck >/dev/null 2>&1 || {
    echo "shellcheck was not found." >&2
    exit 1
}
shellcheck -s sh crates/libreboox/assets/libreboox-setup.sh \
    crates/libreboox/tests/fixtures/fake-adb.sh crates/libreboox/tests/fixtures/fake-tablet.sh \
    scripts/test-setup-sh.sh
cargo test -p libreboox --test setup_script
