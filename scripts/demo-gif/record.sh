#!/bin/bash
# Records the README demo GIF in a throwaway Ubuntu 26.04 GNOME container.
# usage: [DEMO_LANG=en|ko] record.sh BINARY GIF
#   BINARY  synergy-middle for Linux x86_64 (glibc <= 2.43)
#   GIF     where to write the GIF
# The raw take, the marks, the relay log and frames to check go to OUT_DIR
# (default: a new folder from mktemp, printed at the end).
# DEMO_LANG (default en) is the language of the desktop, the relay and the
# captions. Each run has a container and OUT_DIR of its own, so takes in
# both languages can run at once.
# Environment: SCREEN (default 1024x976; layout.py matches it), LATE_MS, LATE_SECS, RISE_TO,
# DOWN_TIMEOUT, UP_TIMEOUT (scene.py), GIF_WIDTH, GIF_FPS, GIF_COLORS, GIF_STATS, GIF_DITHER (post.py),
# REBUILD=1 to rebuild the image (it is also built when the Dockerfile
# changed: the tag is the Dockerfile's hash), CONTRIB (default ../../contrib, the
# repo's contrib folder when this folder is scripts/demo-gif) for the icon
# and launcher install.sh would put in place.
set -euo pipefail
BIN=$(realpath "${1:?usage: record.sh BINARY GIF}")
GIF=$(realpath -m "${2:?usage: record.sh BINARY GIF}")
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=$(realpath -m "${OUT_DIR:-$(mktemp -d -t smv-demo-gif.XXXXXX)}")
DEMO_LANG=${DEMO_LANG:-en}
case "$DEMO_LANG" in en|ko) ;; *) echo "record.sh: DEMO_LANG must be en or ko" >&2; exit 2 ;; esac
IMAGE=smv-u2604-gif:$(sha256sum "$HERE/Dockerfile" | cut -c1-12)
NAME=smv-u2604-gif-$$
CONTRIB=${CONTRIB:-$HERE/../../contrib}
mkdir -p "$OUT"
# The session runs as uid 1000 (the image's user) and writes here.
chmod a+rwx "$OUT"
contrib=()
[ -f "$CONTRIB/synergy-middle.svg" ] && contrib=(-v "$(realpath "$CONTRIB")":/contrib:ro)

if [ -n "${REBUILD:-}" ] || ! docker image inspect "$IMAGE" >/dev/null 2>&1; then
  docker build -t "$IMAGE" "$HERE"
fi
docker run -d --rm --name "$NAME" --hostname demo --network none --shm-size 1g -u 1000:1000 \
  -e PYTHONDONTWRITEBYTECODE=1 -e SCREEN="${SCREEN:-1024x976}" -e DEMO_LANG="$DEMO_LANG" \
  -v "$HERE":/v:ro "${contrib[@]}" -v "$BIN":/opt/synergy-middle:ro -v "$OUT":/out "$IMAGE" /v/start.sh >/dev/null
trap 'docker stop -t 2 "$NAME" >/dev/null 2>&1 || true' EXIT
for _ in $(seq 60); do docker exec "$NAME" test -s /tmp/bus && break; sleep 0.5; done
docker exec "$NAME" test -s /tmp/bus || { echo "record.sh: the session did not start" >&2; exit 1; }
# GNOME Shell loads its extensions and the dock after the socket is up.
sleep 8
docker exec -d "$NAME" bash -c '. /v/env.sh; exec python3 /v/desk.py serve > /tmp/desk.log 2>&1'
for _ in $(seq 40); do docker exec "$NAME" test -S /tmp/desk.sock && break; sleep 0.5; done
docker exec "$NAME" test -S /tmp/desk.sock || { docker exec "$NAME" cat /tmp/desk.log >&2; exit 1; }

pass=()
for v in LATE_MS LATE_SECS RISE_TO DOWN_TIMEOUT UP_TIMEOUT GIF_WIDTH GIF_FPS GIF_COLORS GIF_STATS GIF_DITHER; do
  [ -n "${!v:-}" ] && pass+=(-e "$v")
done
docker exec "$NAME" /v/setup.sh
status=0
docker exec "${pass[@]}" "$NAME" bash -c '. /v/env.sh; python3 /v/scene.py /out' || status=$?
docker exec "$NAME" cat /home/user/.local/state/synergy-middle/synergy-middle.log > "$OUT/relay.log"
docker exec "$NAME" /v/reset.sh
[ "$status" = 0 ] || { echo "record.sh: scene failed, see $OUT/marks.txt" >&2; exit "$status"; }
docker exec "${pass[@]}" "$NAME" python3 /v/post.py /out /out/demo.gif /out/frames
cp "$OUT/demo.gif" "$GIF"
echo "wrote $GIF; take, marks, relay log and frames to check in $OUT"
