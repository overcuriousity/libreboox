#!/usr/bin/env bash
# Checks a libreboox deployment. Needs no credentials.
#
#   check-deploy.sh                    check the deploy files in this repository
#   check-deploy.sh https://HOST       check a running server through its public address (and, run
#                                      on that server, that the package's sync_gateway is stopped)
#
# Options for the second form:
#   --plain-http        skip the TLS check, for a local libreboox without nginx
#   --connect ADDR:PORT connect there instead of resolving HOST; HOST stays the Host header
#
# A run records one "refused" row (GET /api/1/apks) in libreboox's request record.
set -euo pipefail

failed=0
ok() { printf 'ok    %s\n' "$*"; }
fail() {
  printf 'FAIL  %s\n' "$*"
  failed=1
}

# Lines without comments or surrounding blanks.
active() { sed -e 's/[[:space:]]*#.*$//' -e 's/^[[:space:]]*//' -e '/^$/d' "$1"; }

check_files() {
  local root=$1 f user
  local units=("$root"/deploy/*.service)
  [ -e "${units[0]}" ] || {
    fail "no unit files in $root/deploy"
    return
  }
  for f in "${units[@]}"; do
    user=$(active "$f" | sed -n 's/^User=//p' | tail -n 1)
    if active "$f" | grep -qx 'DynamicUser=yes' && [ -z "$user" ]; then
      ok "$(basename "$f") runs as a dynamic user"
    elif [ -n "$user" ] && [ "$user" != root ] && [ "$user" != 0 ]; then
      ok "$(basename "$f") runs as $user"
    else
      fail "$(basename "$f") runs as root"
    fi
    if [ "$(active "$f" | sed -n 's/^ProtectSystem=//p' | tail -n 1)" = strict ]; then
      ok "$(basename "$f") has ProtectSystem=strict"
    else
      fail "$(basename "$f") lacks ProtectSystem=strict"
    fi
  done

  f=$root/deploy/nginx.conf
  if [ ! -f "$f" ]; then
    fail "no $f"
  elif active "$f" | grep -Eq '^(listen[[:space:]]+([^;]*:)?|proxy_pass[[:space:]][^;]*:)498[45]\b'; then
    fail "nginx.conf listens on or forwards to a Sync Gateway port (4984/4985)"
  else
    ok "nginx.conf keeps Sync Gateway's ports (4984/4985) off the network"
  fi

  f=$root/deploy/sync-gateway.json.example
  if [ ! -f "$f" ]; then
    fail "no $f"
  else
    if grep -Eiq '"[a-z_]*(password|passwd|secret|token)[a-z_]*"[[:space:]]*:' "$f"; then
      fail "$(basename "$f") holds an inline secret"
    else
      ok "$(basename "$f") holds no secret"
    fi
    if [ "$(grep -Ec '"(interface|adminInterface)"[[:space:]]*:[[:space:]]*"(127\.0\.0\.1|\[::1\]):' "$f")" = 2 ]; then
      ok "$(basename "$f") binds both Sync Gateway ports to loopback"
    else
      fail "$(basename "$f") binds a Sync Gateway port beyond loopback"
    fi
  fi

  f=$root/config.example.toml
  # A secret is set only as file:///… (a credential); a *_file key names a path.
  if active "$f" | grep -Ei '^[a-z_]*(password|secret|token)[a-z_]*[[:space:]]*=' | grep -Eiv '^[a-z_]*_file[[:space:]]*=' |
    grep -Evq '=[[:space:]]*"file://'; then
    fail "config.example.toml holds an inline secret"
  else
    ok "config.example.toml holds no secret"
  fi
}

check_server() {
  local base=${1%/} plain=$2 connect=$3
  local host scheme code
  scheme=${base%%://*}
  host=${base#*://}
  host=${host%%/*}
  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT

  local opts=(-sS --noproxy '*' --max-time 10 -o "$tmp/body" -D "$tmp/head" -w '%{http_code}')
  [ -z "$connect" ] || opts+=(--connect-to "::$connect")
  get() { curl "${opts[@]}" "$@" 2>"$tmp/err" || true; }
  header() { tr -d '\r' <"$tmp/head" | grep -i "^$1:" | tail -n 1 | cut -d: -f2- | sed 's/^ *//'; }

  if [ "$plain" = 1 ]; then
    echo "skip  TLS (--plain-http)"
  elif [ "$scheme" != https ]; then
    fail "$base is not https"
  else
    code=$(get "$base/healthz")
    if [ "$code" = 200 ]; then
      ok "TLS certificate for $host verifies; /healthz 200"
    else
      fail "TLS or /healthz: ${code:-no answer} $(head -c 200 "$tmp/err")"
    fi
  fi

  # HSTS, read from the /healthz answer above.
  if header Strict-Transport-Security | grep -q '^max-age=[1-9]'; then
    ok "HSTS: $(header Strict-Transport-Security)"
  else
    fail "no Strict-Transport-Security header"
  fi

  code=$(get "$base/api/1/apks")
  if [ "$code" = 404 ] && grep -q '"code":-1' "$tmp/body"; then
    ok "a refused BOOX route answers 404 in the BOOX envelope"
  else
    fail "GET /api/1/apks answers $code $(head -c 120 "$tmp/body")"
  fi

  # Note pages, thumbnails and books reach the blob store as PUTs of several MB: nginx must pass
  # them (client_max_body_size 0). An 8 MiB PUT with a made-up OSS signature goes to libreboox's
  # blob store, which refuses it with 403; a 413 here comes from a proxy in front of libreboox.
  head -c 8388608 /dev/zero >"$tmp/big"
  code=$(get -X PUT --data-binary @"$tmp/big" -H 'Content-Type: application/octet-stream' \
    -H 'Authorization: OSS check-deploy:size' -H "Date: $(LC_ALL=C date -u '+%a, %d %b %Y %H:%M:%S GMT')" \
    "$base/check-deploy/size.bin")
  case "$code" in
    403) ok "an 8 MiB upload reaches libreboox's blob store" ;;
    413) fail "an 8 MiB upload answers 413: nginx needs client_max_body_size 0 in location / (deploy/nginx.conf)" ;;
    *) fail "an 8 MiB upload to the blob store answers ${code:-no answer}, not 403 $(head -c 120 "$tmp/err")" ;;
  esac

  # HTTP/1.1, because a WebSocket upgrade does not cross HTTP/2.
  code=$(get --http1.1 -H 'Connection: Upgrade' -H 'Upgrade: websocket' -H 'Sec-WebSocket-Version: 13' \
    -H 'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==' -H 'Sec-WebSocket-Protocol: BLIP_3+CBMobile_3' \
    "$base/replicate/_blipsync")
  case "$code" in
    401) ok "/replicate without credentials answers 401" ;;
    502 | 504) fail "/replicate answers $code: nginx does not reach libreboox" ;;
    *) fail "/replicate without credentials answers $code, not 401" ;;
  esac

  # As a browser asks; other clients get 401.
  code=$(get -H 'Accept: text/html' "$base/devices")
  case "$code $(header Location)" in
    "303 /auth/sign-in"*) ok "the owner UI sends a signed-out browser to sign-in" ;;
    *) fail "GET /devices answers $code $(header Location), not 303 to /auth/sign-in" ;;
  esac

  if [ -z "$connect" ] && [ "$plain" = 0 ]; then
    for port in 4984 4985 4986; do
      if curl -s --noproxy '*' --connect-timeout 3 --max-time 5 -o /dev/null "http://$host:$port/" 2>/dev/null; then
        fail "Sync Gateway port $port answers on $host"
      else
        ok "port $port is closed on $host"
      fi
    done
  fi
}

# Run on the server itself: the package's own sync_gateway service must not be running.
check_package_unit() {
  command -v systemctl >/dev/null || return 0
  if systemctl is-active --quiet sync_gateway 2>/dev/null; then
    fail "the package's sync_gateway service runs on this machine; see the guide, Sync Gateway step 3"
  elif systemctl cat sync_gateway >/dev/null 2>&1; then
    ok "the package's sync_gateway service is not running on this machine"
  fi
}

main() {
  local plain=0 connect="" base=""
  while [ $# -gt 0 ]; do
    case "$1" in
      --plain-http) plain=1; shift ;;
      --connect) [ $# -ge 2 ] || { echo "--connect needs ADDR:PORT" >&2; exit 2; }; connect=$2; shift 2 ;;
      -h | --help) sed -n '2,12p' "$0"; exit 0 ;;
      -*) echo "Unknown option: $1" >&2; exit 2 ;;
      *) base=$1; shift ;;
    esac
  done
  if [ -z "$base" ]; then
    check_files "$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
  else
    command -v curl >/dev/null || { echo "curl is needed" >&2; exit 2; }
    check_server "$base" "$plain" "$connect"
    check_package_unit
  fi
  if [ "$failed" = 0 ]; then echo "deploy check passed"; else echo "deploy check FAILED" >&2; exit 1; fi
}

main "$@"
