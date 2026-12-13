#!/bin/sh
# Prints THIRD-PARTY-LICENSES: the crates (cargo about), then the font, icon, htmx and adb-bundle licences
# from this repository and from oc-kit, whose assets are embedded in the binary.
# Regenerate the committed copy with: sh scripts/third-party-licenses.sh > THIRD-PARTY-LICENSES
set -eu

kit=$(cargo metadata --format-version 1 --locked | grep -o '"manifest_path":"[^"]*/oc-kit/Cargo.toml"' | head -n 1 |
  sed -e 's/^"manifest_path":"//' -e 's|/Cargo.toml"$||')
[ -n "$kit" ] && [ -d "$kit/assets" ] || { echo "oc-kit's source was not found through cargo metadata." >&2; exit 1; }

cargo about generate --locked about.hbs
# Headers name each file relative to its crate, so no build path ends up in the file. Hidden folders
# (.git, .claude/worktrees with their checkout copies) are skipped.
{
  find . -path ./target -prune -o -path ./dist -prune -o -path './.*' -prune -o -type f \
    \( -name 'OFL-*.txt' -o -name 'LICENSE-lucide.txt' -o -name 'LICENSE-htmx*.txt' -o -name 'LICENSE-yume-chan-*.txt' \) -print |
    sed 's|^\./|libreboox/|'
  (cd "$kit" && find assets -type f \( -name 'OFL-*.txt' -o -name 'LICENSE-lucide.txt' -o -name 'LICENSE-htmx*.txt' \)) |
    sed 's|^|oc-kit/|'
} | sort | while read -r name; do
  case "$name" in
    libreboox/*) f=${name#libreboox/} ;;
    *) f=$kit/${name#oc-kit/} ;;
  esac
  printf '\n\n==== %s ====\n\n' "$name"
  cat "$f"
done
