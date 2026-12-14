#!/bin/sh
# Installs synergy-middle for the current user.
# Works from an unpacked release archive or from a source checkout after
# `cargo build --release`.
set -eu

here=$(cd "$(dirname "$0")" && pwd)

pick() {
    for f in "$@"; do
        if [ -f "$f" ]; then
            echo "$f"
            return 0
        fi
    done
    return 1
}

bin=$(pick "$here/synergy-middle" "$here/target/release/synergy-middle") || {
    echo "synergy-middle binary not found; run cargo build --release first" >&2
    exit 1
}
example=$(pick "$here/config.example.yaml" "$here/contrib/config.example.yaml")
unit=$(pick "$here/synergy-middle.service" "$here/contrib/synergy-middle.service")

conf_home=${XDG_CONFIG_HOME:-$HOME/.config}
conf="$conf_home/synergy-middle/config.yaml"

mkdir -p "$HOME/.local/bin" "$conf_home/synergy-middle" "$conf_home/systemd/user"
install -m 755 "$bin" "$HOME/.local/bin/synergy-middle"
echo "installed $HOME/.local/bin/synergy-middle"

if [ -e "$conf" ]; then
    echo "kept existing $conf"
else
    install -m 644 "$example" "$conf"
    echo "created $conf"
fi

install -m 644 "$unit" "$conf_home/systemd/user/synergy-middle.service"
echo "installed $conf_home/systemd/user/synergy-middle.service"
if ! systemctl --user daemon-reload; then
    echo "systemctl --user daemon-reload failed; run it yourself once a user session is up" >&2
fi

if systemctl --user is-active --quiet synergy-middle 2>/dev/null; then
    echo
    echo "synergy-middle is running; load the new version with:"
    echo "  systemctl --user restart synergy-middle"
else
    echo
    echo "Next:"
    echo "  1. set upstream in $conf to your Synergy server"
    echo "  2. systemctl --user enable --now synergy-middle"
    echo "  3. set the server address in your Synergy client to 127.0.0.1"
fi
