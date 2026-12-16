#!/bin/bash
# Inside the container: the fake Synergy server, the relay (tray only, no
# window yet) and the fake Synergy client. PIDs go to /tmp/*.pid.
# shellcheck source=/dev/null
. /v/env.sh
cp /v/config.yaml "$HOME"/.config/synergy-middle/config.yaml
rm -f /tmp/late /tmp/copy
cd "$HOME" || exit 1
python3 /v/fake_server.py 24799 /tmp/copy > /tmp/fs.log 2>&1 &
echo $! > /tmp/fs.pid
# Without WAYLAND_DISPLAY the windows open through Xwayland.
env -u WAYLAND_DISPLAY "$HOME"/bin/synergy-middle > /tmp/relay.out 2> /tmp/relay.err &
echo $! > /tmp/relay.pid
for _ in $(seq 50); do grep -q "listening on" /tmp/relay.err 2>/dev/null && break; sleep 0.2; done
python3 /v/fake_client.py 24800 /tmp/late > /tmp/fc.log 2>&1 &
echo $! > /tmp/fc.pid
for _ in $(seq 50); do grep -q "connected to upstream" /tmp/relay.err && break; sleep 0.2; done
grep -q "connected to upstream" /tmp/relay.err || { echo "setup: client did not connect" >&2; exit 1; }
sleep 2
