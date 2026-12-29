#!/usr/bin/env bash
# Checks an image of the relay (relay/server/program/Dockerfile): it runs as a user other than
# root on a read-only system, answers, reports itself healthy, keeps its store across a restart,
# stops cleanly, and has the licences of what is in it.
#
# Run: scripts/check-image.sh <image>
set -euo pipefail

image="${1:?the image to check}"
name="cairndb-relay-check-$$"
work="$(mktemp -d)"

cleanup() {
  docker rm -f "$name" >/dev/null 2>&1 || true
  docker volume rm "$name" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "check-image: $1" >&2
  docker logs "$name" >&2 || true
  exit 1
}

# Without `CAIRNDB_RELAY_ORIGIN` the relay must refuse to start.
if docker run --rm --name "$name" "$image" >/dev/null 2>&1; then
  fail "it started without an origin"
fi

docker volume create "$name" >/dev/null
docker run -d --name "$name" --read-only --cap-drop ALL --security-opt no-new-privileges \
  -v "$name:/data" -p 127.0.0.1::8080 \
  -e CAIRNDB_RELAY_ORIGIN=https://relay.example.org -e CAIRNDB_RELAY_ADMISSION=closed \
  "$image" >/dev/null

wait_healthy() {
  local state
  for _ in $(seq 60); do
    state="$(docker inspect -f '{{.State.Health.Status}}' "$name")"
    [ "$state" = healthy ] && return
    sleep 1
  done
  fail "it is not healthy after a minute: $state"
}

wait_healthy
address="$(docker port "$name" 8080/tcp | head -n 1)"
[ "$(curl -fsS "http://$address/v1/health")" = ok ] || fail "it does not answer"

user="$(docker inspect -f '{{.Config.User}}' "$name")"
case "$user" in "" | root | 0 | 0:*) fail "it runs as root" ;; esac

docker stop "$name" >/dev/null
[ "$(docker inspect -f '{{.State.ExitCode}}' "$name")" = 0 ] || fail "it did not stop cleanly"
docker cp "$name:/data/." "$work/data" >/dev/null
[ -s "$work/data/cairndb-relay.sqlite3" ] || fail "it kept no store in its volume"
docker start "$name" >/dev/null
wait_healthy

docker cp "$name:/usr/share/doc/cairndb-relay" "$work/licences" >/dev/null
for file in LICENSE-APACHE LICENSE-MIT THIRD-PARTY-NOTICES.txt; do
  [ -s "$work/licences/$file" ] || fail "it has no $file"
done
echo "check-image: $image is as it should be ($(docker inspect -f '{{.Architecture}}' "$image"))"
