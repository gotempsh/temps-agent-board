#!/bin/sh
# Builds the plugin and the delivery check, then runs the check against the
# plugin. Needs the vendor/temps checkout, the built UI in web/dist, Docker
# and the sqlite3 command. The first build compiles part of Temps and takes
# several minutes.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)

# Start from the versions Temps locks, so its crates build as they do there.
[ -f "$here/Cargo.lock" ] || cp "$root/vendor/temps/Cargo.lock" "$here/Cargo.lock"

# Docker Desktop alternatives keep their socket elsewhere; use the one the
# docker command is set up for.
if [ -z "${DOCKER_HOST:-}" ] && command -v docker >/dev/null 2>&1; then
  DOCKER_HOST=$(docker context inspect --format '{{.Endpoints.docker.Host}}')
  export DOCKER_HOST
fi

(cd "$root" && cargo build --locked --bin temps-agent-board)
cd "$here"
mkdir -p target
cargo run --quiet -- "$root/target/debug/temps-agent-board" "$@" 2>"$here/target/host.log" || {
  status=$?
  echo "The check failed. The host's log is in $here/target/host.log" >&2
  exit "$status"
}
