#!/bin/sh
# Read-only look at what libreboox holds for notebooks (Stage 0 of the notebooks-to-engram design).
# Prints key layouts, sizes, file types, zip member names and NoteModel field names with value
# types. Prints no note text, no titles, no stroke data. Writes nothing.
#
# Usage: sh notes-inspect.sh [data_dir] [gateway_admin_url] [gateway_db]
# Needs: sqlite3, file, sha256sum, unzip, curl, jq. For a gateway with admin auth, set
# GW_AUTH=user:password.
set -eu
DATA=${1:-/var/lib/libreboox}
GW=${2:-http://127.0.0.1:4985}
GWDB=${3:-neocloud}
DB="$DATA/libreboox.sqlite"
q() { sqlite3 -readonly -separator '|' "$DB" "$1"; }

echo "== Key layouts under <uid>/note/ (long ids shown as <id>), with counts"
q "SELECT key FROM blob WHERE key LIKE '%/note/%'" \
  | sed -E 's/[0-9A-Za-z_-]{16,}/<id>/g; s/[0-9]{6,}/<n>/g' | sort | uniq -c | sort -rn | head -60

UID_=$(q "SELECT key FROM blob WHERE key LIKE '%/note/%' LIMIT 1" | cut -d/ -f1)
DOC=$(q "SELECT key FROM blob WHERE key LIKE '%/note/%' AND key NOT LIKE '%/note/pb/%' ORDER BY modified DESC LIMIT 1" | cut -d/ -f3)
echo
echo "== Files of the most recently changed notebook (<doc> = its id)"
q "SELECT key, size, COALESCE(content_type,''), COALESCE(file,'') FROM blob
   WHERE key LIKE '$UID_/note/$DOC/%' OR (key LIKE '$UID_/note/pb/%' AND key LIKE '%$DOC%')
   ORDER BY key" | while IFS='|' read -r k s ct f; do
  h=$(printf %s "$k" | sha256sum | cut -c1-64)
  p="$DATA/blobs/$(printf %s "$h" | cut -c1-2)/$h"
  [ -f "$p" ] || p="$f"
  t=$( [ -f "$p" ] && file -b "$p" | cut -c1-70 || echo "file not found")
  echo "$(printf %s "$k" | sed "s/$DOC/<doc>/g; s/^$UID_/<uid>/")  $s bytes  [$ct]  $t"
  case "$t" in Zip*) unzip -Z1 "$p" 2>/dev/null | sed "s/$DOC/<doc>/g; s/^/      member: /" | head -20;; esac
done

echo
echo "== NoteModel field names and value types (one notebook record, values not shown)"
AUTH=""; [ -n "${GW_AUTH:-}" ] && AUTH="-u $GW_AUTH"
for ch in NOTE_TREE NOTE; do
  echo "-- channel <uid>-$ch"
  curl -fsS $AUTH "$GW/$GWDB/_changes?filter=sync_gateway/bychannel&channels=$UID_-$ch&include_docs=true&limit=20" \
    | jq -r '[.results[].doc | select(. != null)] | (map(select(.type == 1)) + .)[0]
          | if . == null then "no document" else
            . as $d | [paths(scalars) as $p
              | ($p | map(tostring) | join(".") | gsub("\\.[0-9]+"; "[]") | gsub("[0-9A-Za-z_-]{16,}"; "<id>"))
                + " : " + ($d | getpath($p) | type)] | unique | .[] end' 2>/dev/null || echo "could not read this channel"
done
