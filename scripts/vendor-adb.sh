#!/bin/sh
# The browser runner's adb library (Tango, `@yume-chan/*`, MIT), vendored as one ES module.
#
#   sh scripts/vendor-adb.sh fetch DIR   downloads the pinned npm tarballs into DIR and checks their SHA-256
#                                        (scripts/bundle.sh keeps them in the source archive, OPS-07)
#   sh scripts/vendor-adb.sh bundle      rebuilds crates/libreboox/assets/vendor/adb/ from those tarballs with the
#                                        pinned esbuild (needs curl, node and npm; works in a temporary directory)
#
# A version change: edit PACKAGES (name, version, sha256 of the registry tarball), run `bundle`, update VENDORED.md.
set -eu

ESBUILD=0.28.2
REGISTRY=${NPM_REGISTRY:-https://registry.npmjs.org}
OUT=crates/libreboox/assets/vendor/adb
# name version sha256: the three packages the runner uses, then everything they import at run time.
PACKAGES='adb 2.6.4 1976f09eff460f3166d7eb15b73f0cc7438bcd5422fe2134618651992a063666
adb-daemon-webusb 2.3.2 f4a4c5c3ad3ab23376b8b474790e81299322bc50b06a7a9a15efb5397b0376fa
adb-credential-web 2.1.0 000f2f4447407843ac3617b8bfa46bb8739fca94adac6ccddbaed70f057cd111
async 4.2.2 e5cc5171f82f783cb8d6b258db1622cfae8b3625c0cc75256b8ba8c4508c67d4
event 2.0.0 4cdd913416656b411102aa4c537f362542d82fafbe45384930f642d27fce12ab
no-data-view 2.0.0 77d0cda8381bb817843a791939260db930cabbc27685f307e18ac9db69216fcc
stream-extra 2.6.1 53ad5a4a6f5626fe97ab4fb20d0504aaae4db9cd7ac817393c41c5243e0ecc3d
struct 2.3.2 90461ffc34b3292ea0344f07d6b6244d95879088c3ebce1bac72fca36ff1e72c'

fetch() {
  dir=$1
  mkdir -p "$dir"
  printf '%s\n' "$PACKAGES" | while read -r name version sum; do
    file="$dir/yume-chan-$name-$version.tgz"
    curl -fsSL -o "$file" "$REGISTRY/@yume-chan/$name/-/$name-$version.tgz"
    printf '%s  %s\n' "$sum" "$file" | sha256sum -c --quiet - ||
      { echo "$file does not match its pinned SHA-256." >&2; exit 1; }
  done
}

bundle() {
  [ -d "$OUT" ] || { echo "Run this from the repository root." >&2; exit 1; }
  work=$(mktemp -d)
  trap 'rm -rf "$work"' EXIT
  fetch "$work/tgz"
  printf '%s\n' "$PACKAGES" | while read -r name version _; do
    mkdir -p "$work/node_modules/@yume-chan/$name"
    tar -xzf "$work/tgz/yume-chan-$name-$version.tgz" -C "$work/node_modules/@yume-chan/$name" --strip-components=1
    cp "$work/node_modules/@yume-chan/$name/LICENSE" "$OUT/LICENSE-yume-chan-$name.txt"
  done
  # The bundler lives apart, so npm leaves the extracted tarballs alone.
  mkdir -p "$work/tool"
  printf '{"private":true}\n' > "$work/tool/package.json"
  (cd "$work/tool" && npm install --silent --ignore-scripts --no-audit --no-fund --no-save "esbuild@$ESBUILD" >/dev/null)
  cat > "$work/entry.mjs" <<'EOF'
export { Adb, AdbDaemonTransport } from "@yume-chan/adb";
export { AdbDaemonWebUsbDevice, AdbDaemonWebUsbDeviceManager } from "@yume-chan/adb-daemon-webusb";
export { default as AdbWebCredentialStore } from "@yume-chan/adb-credential-web";
export { ReadableStream } from "@yume-chan/stream-extra";
EOF
  # Run from the sources, so the bundle's path comments name no build directory.
  (cd "$work" && tool/node_modules/.bin/esbuild entry.mjs --bundle --format=esm --platform=browser --target=es2022 \
    --legal-comments=inline --charset=utf8 --outfile=adb.mjs --log-level=warning)
  cp "$work/adb.mjs" "$OUT/adb.mjs"
}

case ${1:-} in
  fetch) [ -n "${2:-}" ] || { echo "usage: $0 fetch DIR" >&2; exit 1; }; fetch "$2" ;;
  bundle) bundle ;;
  *) echo "usage: $0 fetch DIR | bundle" >&2; exit 1 ;;
esac
