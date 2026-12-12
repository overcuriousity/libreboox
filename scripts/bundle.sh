#!/bin/sh
# Builds the offline release bundles from the musl binaries in DIST/bin:
# one archive per target (binary, install files, licences, SHA256SUMS) plus a vendored source archive.
# Paths can be overridden: INSTALL_SH, SERVICE, NGINX, AIRGAP, CONFIG.
# libreboox adds Sync Gateway's unit and config example, the guide and check-deploy.sh, and takes
# THIRD-PARTY-LICENSES from scripts/third-party-licenses.sh.
# REPO (owner/name, default $GITHUB_REPOSITORY) is the release install.sh downloads from.
# COMPANION_APK (required) is the companion APK every bundle ships as companion.apk; release.yml
# downloads it per companion.lock and checks it first.
# For tests: LICENSES names a ready THIRD-PARTY-LICENSES file, SRC_ARCHIVE=0 skips the vendored
# source archive.
set -eu

app=$1
version=$2
dist=$3
install_sh=${INSTALL_SH:-install.sh}
service=${SERVICE:-deploy/libreboox.service}
nginx=${NGINX:-deploy/nginx.conf}
airgap=${AIRGAP:-AIRGAP.md}
config=${CONFIG:-config.example.toml}
repo=${REPO:-${GITHUB_REPOSITORY:-}}
[ -n "$repo" ] || { echo "Set REPO=owner/name; install.sh downloads its release from there." >&2; exit 1; }
companion=${COMPANION_APK:-}
[ -n "$companion" ] && [ -f "$companion" ] || {
  echo "Set COMPANION_APK to the companion APK every bundle ships (release.yml fetches it per companion.lock)." >&2
  exit 1
}
out="$dist/out"
mkdir -p "$out"
sed -e "s|@APP@|$app|g" -e "s|@VERSION@|$version|g" -e "s|@REPO@|$repo|g" "$install_sh" > "$dist/install.sh"

if [ "${SRC_ARCHIVE:-1}" != 0 ]; then
  mkdir -p "$dist/src/.cargo"
  git archive --format=tar HEAD | tar -C "$dist/src" -xf -
  # The printed source replacement points at the build path; inside the archive it is ./vendor.
  cargo vendor --locked --versioned-dirs "$dist/src/vendor" | sed 's|^directory = .*|directory = "vendor"|' > "$dist/src/.cargo/config.toml"
  # The browser runner's adb bundle is built from these npm tarballs (crates/libreboox/assets/vendor/adb/VENDORED.md).
  sh scripts/vendor-adb.sh fetch "$dist/src/npm"
  tar -C "$dist" -czf "$out/$app-$version-src-vendored.tar.gz" --transform "s|^src|$app-$version|" src
fi

# oc-kit embeds fonts, icons and htmx; their licences come from its source.
if [ -n "${LICENSES:-}" ]; then
  cp "$LICENSES" "$dist/THIRD-PARTY-LICENSES"
else
  sh scripts/third-party-licenses.sh > "$dist/THIRD-PARTY-LICENSES"
fi

for target in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
  name="$app-$version-$target"
  dir="$dist/$name"
  mkdir -p "$dir"
  install -m 0755 "$dist/bin/bin-$target/$app" "$dir/$app"
  printf '%s\n' "$app" > "$dir/name"
  sed "s/@APP@/$app/g" "$service" > "$dir/$app.service"
  cp "$nginx" "$dir/nginx.conf"
  cp "$airgap" "$dir/AIRGAP.md"
  cp "$config" "$dir/config.example.toml"
  cp "$dist/THIRD-PARTY-LICENSES" "$dir/THIRD-PARTY-LICENSES"
  cp "$dist/install.sh" "$dir/install.sh"
  cp deploy/sync-gateway.service deploy/sync-gateway.json.example docs/guide.md scripts/check-deploy.sh "$dir/"
  install -m 0644 "$companion" "$dir/companion.apk"
  (cd "$dir" && sha256sum -- * | grep -v ' SHA256SUMS$' > SHA256SUMS)
  tar -C "$dist" -czf "$out/$name-offline.tar.gz" "$name"
done
cp "$dist/install.sh" "$out/install.sh"
(cd "$out" && sha256sum -- *.tar.gz install.sh > SHA256SUMS)
