#!/usr/bin/env bash
# Sync Gateway 3.2.2 Community on rosmar (SQLite) in rootless podman.
# Usage: gateway-fixture.sh up|down|status|restart
# Ports (127.0.0.1 only): public 19767 -> 4984, admin 19768 -> 4985.
# Sync Gateway 3.2.2 cannot persist database config on rosmar (see
# docs/research/gateway-rosmar.md), so it runs in legacy, file-defined mode.
# rosmar cannot do admin authentication ("Authorization not possible with Walrus
# server"), so the admin API is unauthenticated and protected only by the
# 127.0.0.1 port binding. No credential file is needed.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
dir="$root/fixtures/gateway"
name="${LIBREBOOX_GATEWAY_CONTAINER:-libreboox-gateway-fixture}"
volume="${LIBREBOOX_GATEWAY_VOLUME:-libreboox-gateway-rosmar}"
image="${LIBREBOOX_GATEWAY_IMAGE:-docker.io/couchbase/sync-gateway:3.2.2-community}"

running() {
  [ "$(podman container inspect -f '{{.State.Running}}' "$name" 2>/dev/null || echo false)" = true ]
}

wait_ready() {

  for _ in $(seq 1 60); do
    if curl -fs -o /dev/null --max-time 2 http://127.0.0.1:19767/; then
      return 0
    fi
    sleep 1
  done
  echo "gateway did not become ready; last logs:" >&2
  podman logs --tail 30 "$name" >&2 || true
  return 1
}

up() {
  podman volume exists "$volume" || podman volume create "$volume" >/dev/null
  if podman container exists "$name"; then
    running || podman start "$name" >/dev/null
  else
    podman run -d --name "$name" \
      -p 127.0.0.1:19767:4984 -p 127.0.0.1:19768:4985 \
      -v "$dir/config.json:/etc/sync_gateway/config.json:ro,Z" \
      -v "$volume:/rosmar:Z" \
      "$image" --disable_persistent_config=true \
      --api.admin_interface_authentication=false \
      --api.metrics_interface_authentication=false \
      /etc/sync_gateway/config.json >/dev/null
  fi
  wait_ready
  echo "gateway up: public http://127.0.0.1:19767 admin http://127.0.0.1:19768"
}

down() {
  # Removes the container, keeps the data volume.
  podman rm -f "$name" >/dev/null 2>&1 || true
  echo "gateway down (volume $volume kept)"
}

restart() {
  podman restart -t 10 "$name" >/dev/null
  wait_ready
}

status() {
  if running; then
    echo "running"
  else
    echo "stopped"
    return 1
  fi
}

case "${1:-}" in
  up) up ;;
  down) down ;;
  restart) restart ;;
  status) status ;;
  *) echo "usage: $0 up|down|status|restart" >&2; exit 2 ;;
esac
