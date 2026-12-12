#!/usr/bin/env bash
# Builds the small APK fixtures for tests/apk.rs and tests/tablet_apps.rs from companion-debug.apk
# (a debug build of the companion, copied in by hand). TEST ONLY: the second key is a throwaway made
# in a temporary directory and deleted on exit; it is not and never becomes a release key.
#
#   other-key.apk   the companion's binary manifest alone, signed with the throwaway key (v3 only:
#                   apksigner leaves v2 out at min SDK 30)
#   unsigned.apk    the same manifest, no signature
#   same-key.apk    the same manifest, signed (v2) with the Android debug key that signed companion-debug.apk
#                   (~/.android/debug.keystore, made by the Android build tools, not by this script)
#   no-manifest.apk a zip without AndroidManifest.xml
#
# Needs the Android SDK build tools (zipalign, apksigner) and a JDK (keytool).
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
sdk="${ANDROID_HOME:-$HOME/Android/Sdk}"
# shellcheck disable=SC2012
bt="$(ls -d "$sdk"/build-tools/* | sort -V | tail -1)"
export JAVA_HOME="${JAVA_HOME:-$HOME/.local/share/jdks/jdk-17.0.21.1+2}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

cd "$tmp"
unzip -q "$here/companion-debug.apk" AndroidManifest.xml
zip -q -X -0 manifest-only.zip AndroidManifest.xml
"$bt/zipalign" -f 4 manifest-only.zip unsigned.apk

"$JAVA_HOME/bin/keytool" -genkeypair -keystore test-only.p12 -storetype PKCS12 -storepass test-only \
  -alias test-only -keyalg EC -groupname secp256r1 -validity 3650 -dname "CN=libreboox test fixture only" 2>/dev/null
"$bt/apksigner" sign --ks test-only.p12 --ks-pass pass:test-only --ks-key-alias test-only \
  --min-sdk-version 30 --v1-signing-enabled false --v2-signing-enabled true --v3-signing-enabled true \
  --out other-key.apk unsigned.apk 2>/dev/null

debug="$HOME/.android/debug.keystore"
"$bt/apksigner" sign --ks "$debug" --ks-pass pass:android --ks-key-alias androiddebugkey \
  --min-sdk-version 30 --v1-signing-enabled false --v2-signing-enabled true --v3-signing-enabled false \
  --out same-key.apk unsigned.apk 2>/dev/null

echo "not a manifest" > README.txt
zip -q -X no-manifest.apk README.txt

cp unsigned.apk other-key.apk same-key.apk no-manifest.apk "$here/"
ls -l "$here"/*.apk
