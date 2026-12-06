#!/usr/bin/env bash
# Switches the service `forga` between the Nest server (node) and the Rust server (rust). Only this service is
# replaced: the database, Caddy, the volumes and the data stay untouched.
#
#   docker/switch-backend.sh rust     applies pending migrations with the Nest image, builds and starts the Rust server
#   docker/switch-backend.sh node     back to the Nest server (the image forga:latest stays in place)
#   docker/switch-backend.sh status   which backend answers
#
# Profiles of the compose file (e.g. https-internal) as usual: COMPOSE_PROFILES=https-internal docker/switch-backend.sh rust
# Take a backup of the database first (docker/backup.sh); the script only reminds of it.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"
BASE=(-f compose.yml)
RUST=(-f compose.yml -f compose.rust-switch.yml)
WAIT_SECONDS="${FORGA_SWITCH_WAIT:-120}"

compose() { docker compose "$@"; }

backend() {
  local image
  image=$(docker inspect --format '{{.Config.Image}}' "$(compose "${BASE[@]}" ps -q forga 2>/dev/null | head -1)" 2>/dev/null || true)
  case "$image" in
    forga-rust*) echo rust ;;
    forga*) echo node ;;
    *) echo none ;;
  esac
}

# Waits until the service answers: the health check of the Rust image; the Nest image has none, so ask the process.
wait_ready() {
  local target=$1 id state i
  for ((i = 0; i < WAIT_SECONDS; i += 2)); do
    id=$(compose "${BASE[@]}" ps -q forga | head -1)
    if [[ -n "$id" ]]; then
      if [[ "$target" == rust ]]; then
        state=$(docker inspect --format '{{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$id")
        [[ "$state" == healthy ]] && return 0
      elif docker exec "$id" node -e "fetch('http://127.0.0.1:3000/api/core/session').then(() => process.exit(0), () => process.exit(1))" 2>/dev/null; then
        return 0
      fi
    fi
    sleep 2
  done
  echo "forga did not become ready within ${WAIT_SECONDS} s; log: docker compose logs --tail 80 forga" >&2
  return 1
}

case "${1:-}" in
  status)
    echo "backend: $(backend)"
    ;;
  rust)
    [[ "$(backend)" == rust ]] && { echo "Rust already serves."; exit 0; }
    echo "Reminder: back up the database first (docker/backup.sh)."
    # The migrations come from the Nest image of this very checkout: keep what ran before under its own name (way
    # back to the previous state), then build the Nest image of the checkout (migration step and way back).
    if docker image inspect forga:latest >/dev/null 2>&1; then
      docker tag forga:latest forga:node-previous
      echo "Previous Nest image kept as forga:node-previous"
    fi
    compose "${BASE[@]}" build forga
    docker tag forga:latest "forga:node-$(git rev-parse --short HEAD 2>/dev/null || date +%Y%m%d%H%M)"
    compose "${RUST[@]}" build forga
    compose "${RUST[@]}" up -d db
    # Only the schema, with the Nest image; Nest is not running afterwards.
    compose "${RUST[@]}" --profile migrate run --rm --no-deps forga-migrate
    compose "${RUST[@]}" up -d --no-deps forga
    wait_ready rust
    echo "Rust serves (image forga-rust:latest). Way back: docker/switch-backend.sh node"
    ;;
  node)
    [[ "$(backend)" == node ]] && { echo "Nest already serves."; exit 0; }
    if ! docker image inspect forga:latest >/dev/null 2>&1; then
      if docker image inspect forga:node-previous >/dev/null 2>&1; then docker tag forga:node-previous forga:latest
      else compose "${BASE[@]}" build forga; fi
    fi
    # No `--build`: the image that ran before is used.
    compose "${BASE[@]}" up -d --no-deps forga
    wait_ready node
    echo "Nest serves (image forga:latest)."
    ;;
  *)
    echo "Usage: $0 rust|node|status" >&2
    exit 2
    ;;
esac
