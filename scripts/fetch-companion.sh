#!/bin/sh
# The companion APK every libreboox release bundles, as companion.lock pins it.
#
#   fetch-companion.sh --lint            companion.lock is empty (no companion release yet) or well formed
#   fetch-companion.sh --check           companion.lock is filled in and well formed (release.yml)
#   fetch-companion.sh OUT [LIBREBOOX]   downloads url= over https to OUT and refuses it unless its
#                                        SHA-256 is sha256=; with a libreboox binary, also checks the
#                                        package, version and signing certificate (inspect-apk)
#
# LOCK overrides the lock file (default companion.lock in the current directory).
set -eu

lock=${LOCK:-companion.lock}
die() { echo "$*" >&2; exit 1; }
[ -f "$lock" ] || die "$lock is missing."

# Every line is blank, a # comment, or one of the four keys, each exactly once.
bad=$(awk '
  /^[ \t]*$/ || /^#/ { next }
  /^(version|url|sha256|cert_sha256)=/ {
    k = substr($0, 1, index($0, "=") - 1)
    if (seen[k]++) { print "line " NR ": " k "= appears twice"; failed = 1; exit }
    next
  }
  { print "line " NR ": not key=value with key version, url, sha256 or cert_sha256: " $0; failed = 1; exit }
  END {
    if (!failed && !("version" in seen && "url" in seen && "sha256" in seen && "cert_sha256" in seen))
      print "it needs the lines version=, url=, sha256= and cert_sha256= (values may be empty)"
  }
' "$lock")
[ -z "$bad" ] || die "$lock is malformed: $bad"

value() { sed -n "s/^$1=//p" "$lock"; }
version=$(value version)
url=$(value url)
sha=$(value sha256)
cert=$(value cert_sha256)

empty() { [ -z "$version$url$sha$cert" ]; }

lint() {
  case "$version" in ''|*[!0-9A-Za-z.+-]*) die "$lock: version= must be set to letters, digits, . + or - only; got '$version'." ;; esac
  case "$url" in
    https://github.com/*/releases/download/v"$version"/*.apk) ;;
    *) die "$lock: url= must be the GitHub release asset of v$version (https://github.com/…/releases/download/v$version/….apk)." ;;
  esac
  for h in "$sha" "$cert"; do
    [ "${#h}" -eq 64 ] || die "$lock: sha256= and cert_sha256= are 64 lower-case hex digits."
    case "$h" in *[!0-9a-f]*) die "$lock: sha256= and cert_sha256= are 64 lower-case hex digits." ;; esac
  done
}

case "${1:-}" in
  --lint)
    if empty; then
      echo "$lock is empty: no companion release is pinned yet (release.yml refuses to run until it is)."
      exit 0
    fi
    lint
    echo "$lock pins libreboox Companion $version."
    exit 0
    ;;
  --check)
    empty && die "$lock is empty: cut a companion release first (libreboox-companion: scripts/release.sh VERSION --publish) and paste the companion.lock it prints. See docs/guide.md, section 8."
    lint
    exit 0
    ;;
  ''|-*) die "Usage: fetch-companion.sh --lint | --check | OUT [LIBREBOOX]" ;;
esac

out=$1
bin=${2:-}
empty && die "$lock is empty: cut a companion release first and paste the companion.lock it prints (docs/guide.md, section 8)."
lint
command -v curl >/dev/null 2>&1 || die "curl is needed to download the companion."
mkdir -p "$(dirname "$out")"
curl -fsSL --proto '=https' --proto-redir '=https' -o "$out.part" "$url" || die "Download failed: $url"
got=$(sha256sum "$out.part" | cut -d' ' -f1)
if [ "$got" != "$sha" ]; then
  rm -f "$out.part"
  die "Checksum mismatch for $url: got $got, companion.lock pins $sha. Nothing was bundled."
fi
if [ -n "$bin" ]; then
  info=$("$bin" inspect-apk "$out.part") || { rm -f "$out.part"; die "libreboox cannot read the downloaded companion."; }
  field() { printf '%s\n' "$info" | sed -n "s/^$1=//p"; }
  [ "$(field package)" = dev.overcuriousity.libreboox.companion ] || { rm -f "$out.part"; die "The download is $(field package), not libreboox Companion."; }
  [ "$(field version_name)" = "$version" ] || { rm -f "$out.part"; die "The download is version $(field version_name), companion.lock pins $version."; }
  [ "$(field cert_sha256)" = "$cert" ] || { rm -f "$out.part"; die "The download is signed with certificate $(field cert_sha256), companion.lock pins $cert."; }
fi
mv -f "$out.part" "$out"
echo "libreboox Companion $version: $out (SHA-256 $sha, certificate $cert)"
