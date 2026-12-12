#!/usr/bin/env bash
# Regenerates crates/libreboox/.sqlx against a throwaway database that has oc-kit's
# migrations and libreboox's. Run after changing any sqlx::query! or a migration.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

kit_manifest="$(cd "$root" && cargo metadata --format-version 1 \
  | python3 -I -c 'import json,sys
for p in json.load(sys.stdin)["packages"]:
    if p["name"] == "oc-kit":
        print(p["manifest_path"])
        break')"
[ -n "$kit_manifest" ] || { echo "oc-kit not found in cargo metadata" >&2; exit 1; }
kit_migrations="$(dirname "$kit_manifest")/migrations"

mkdir "$tmp/migrations"
cp "$kit_migrations"/*.sql "$root"/crates/libreboox/migrations/*.sql "$tmp/migrations/"

export DATABASE_URL="sqlite://$tmp/prepare.sqlite"
sqlx database create
sqlx migrate run --source "$tmp/migrations"
cd "$root/crates/libreboox"
cargo sqlx prepare -- --all-targets
