#!/usr/bin/env bash
# Go/no-go smoke test for Sync Gateway on rosmar. Needs a running fixture
# (scripts/gateway-fixture.sh up). Writes a doc into database `neocloud`.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
fixture="$here/../../scripts/gateway-fixture.sh"
admin="http://127.0.0.1:19768"
public="http://127.0.0.1:19767"
db="neocloud"
user="q_test"
doc="doc-$(date +%s)"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

ok() { echo "ok  $*"; }
die() { echo "FAIL $*" >&2; exit 1; }
status() { # status <expected> <curl args...>: print body to $tmp/body
  local want="$1" got
  shift
  got="$(curl -sS --max-time 60 -o "$tmp/body" -w '%{http_code}' "$@")"
  [ "$got" = "$want" ] || { echo "FAIL expected $want got $got" >&2; head -c 400 "$tmp/body" >&2; echo >&2; exit 1; }
}

# 1. database. The sync function (from AragoniteAlexandriaServer
# internal/boox/manage.go:57-61) lives in config.json, which defines `neocloud`
# (guest disabled, shared bucket access). Also prove REST creation works.
sync_fn="$(jq -r .databases.neocloud.sync "$here/config.json")"
status 200 "$admin/_all_dbs"
jq -e 'index("neocloud")' "$tmp/body" >/dev/null || die "neocloud not loaded from config.json"
ok "database $db loaded on rosmar from config.json"
status 200 "$admin/$db/_config"
curl -sS -o /dev/null -X DELETE "$admin/scratch/" || true
jq -n --arg s "$sync_fn" '{server:"rosmar:/rosmar",bucket:"scratch",num_index_replicas:0,enable_shared_bucket_access:true,guest:{disabled:true},sync:$s}' >"$tmp/dbcfg.json"
status 201 -X PUT -H 'Content-Type: application/json' --data @"$tmp/dbcfg.json" "$admin/scratch/"
status 200 -X DELETE "$admin/scratch/"
ok "database creation over the admin REST API works (scratch db)"
status 401 "$public/$db/" ; ok "guest access refused (401)"

# 2. user
curl -sS -o /dev/null -X DELETE "$admin/$db/_user/$user" || true
status 201 -X PUT -H 'Content-Type: application/json' \
  --data "{\"password\":\"$(head -c 12 /dev/urandom | od -An -tx1 | tr -d ' \n')\",\"admin_channels\":[\"$user\"]}" \
  "$admin/$db/_user/$user"
ok "user $user created"

# 3. session cookie
status 200 -X POST -H 'Content-Type: application/json' \
  --data "{\"name\":\"$user\"}" "$admin/$db/_session"
cookie="$(jq -r '.cookie_name + "=" + .session_id' "$tmp/body")"
case "$cookie" in *null*|"") die "no session cookie" ;; esac
ok "session created"

# 4. doc (public API, as the user)
status 201 -X PUT -H "Cookie: $cookie" -H 'Content-Type: application/json' \
  --data '{"user":"q_test","dbId":"q_test-1"}' "$public/$db/$doc"
rev="$(jq -r .rev "$tmp/body")"
ok "doc written rev=$rev"
status 403 -X PUT -H "Cookie: $cookie" -H 'Content-Type: application/json' \
  --data '{"user":"other","dbId":"other-1"}' "$public/$db/${doc}-foreign"
ok "sync function rejects foreign user"

# 5. 5 MB attachment
head -c 5242880 /dev/urandom >"$tmp/att.bin"
want="$(sha256sum "$tmp/att.bin" | cut -d' ' -f1)"
status 201 -X PUT -H "Cookie: $cookie" -H 'Content-Type: application/octet-stream' \
  --data-binary @"$tmp/att.bin" "$public/$db/$doc/blob?rev=$rev"
ok "5 MB attachment stored"

# 6. changes on admin
status 200 "$admin/$db/_changes?since=0"
jq -e --arg d "$doc" '.results[] | select(.id==$d)' "$tmp/body" >/dev/null || die "$doc not in _changes"
ok "admin _changes lists $doc"

# 7. restart
"$fixture" restart >/dev/null
ok "container restarted"

# 8. read back and compare
status 200 -H "Cookie: $cookie" "$public/$db/$doc"
[ "$(jq -r .dbId "$tmp/body")" = "q_test-1" ] || die "doc content changed"
ok "doc present after restart"
status 200 -H "Cookie: $cookie" "$public/$db/$doc/blob"
cp "$tmp/body" "$tmp/att.out"
got="$(sha256sum "$tmp/att.out" | cut -d' ' -f1)"
[ "$got" = "$want" ] || die "attachment sha256 mismatch ($got vs $want)"
ok "attachment sha256 matches after restart ($got)"

# 9. BLIP upgrade
curl -sS --http1.1 -i -N --max-time 5 -o "$tmp/blip.head" \
  -H "Cookie: $cookie" -H 'Connection: Upgrade' -H 'Upgrade: websocket' \
  -H 'Sec-WebSocket-Version: 13' -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==' \
  -H 'Sec-WebSocket-Protocol: BLIP_3+CBMobile_3' "$public/$db/_blipsync" 2>/dev/null || true
head -1 "$tmp/blip.head" | grep -q ' 101 ' || { head -5 "$tmp/blip.head" >&2; die "_blipsync did not answer 101"; }
grep -qi '^sec-websocket-protocol: BLIP_3+CBMobile_3' "$tmp/blip.head" || die "subprotocol not echoed"
ok "_blipsync answers 101 with BLIP_3+CBMobile_3"
echo "smoke passed"
