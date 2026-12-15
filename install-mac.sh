#!/bin/sh
# Installs synergy-middle for the current user on macOS, from an unpacked
# release archive (synergy-middle.app next to this script).
#
#   install-mac.sh              copy synergy-middle.app to ~/Applications,
#                               start it now and at every login (LaunchAgent)
#   install-mac.sh --uninstall  remove everything but the config file
#
# The app is not signed by a known developer. Running this script with sh
# takes the quarantine flag off the installed copy, so macOS opens it
# without asking.
set -eu

usage() {
    echo "usage: $0 [--uninstall]"
}

action=install
case $# in
0) ;;
1)
    case $1 in
    --uninstall) action=uninstall ;;
    -h | --help)
        usage
        exit 0
        ;;
    *)
        usage >&2
        exit 2
        ;;
    esac
    ;;
*)
    usage >&2
    exit 2
    ;;
esac

if [ "$(uname -s)" != Darwin ]; then
    echo "install-mac.sh is for macOS; use install.sh on Linux" >&2
    exit 1
fi

here=$(cd "$(dirname "$0")" && pwd)
label=io.github.jollaman999.synergy-middle
app="$HOME/Applications/synergy-middle.app"
program="$app/Contents/MacOS/synergy-middle"
agent="$HOME/Library/LaunchAgents/$label.plist"
conf_dir="$HOME/Library/Application Support/synergy-middle"
conf="$conf_dir/config.yaml"
domain="gui/$(id -u)"

pick() {
    for f in "$@"; do
        if [ -e "$f" ]; then
            echo "$f"
            return 0
        fi
    done
    return 1
}

running() {
    pgrep -x synergy-middle >/dev/null 2>&1
}

agent_loaded() {
    launchctl print "$domain/$label" >/dev/null 2>&1
}

# Stops the copy launchd started and unloads the agent.
stop_agent() {
    if agent_loaded; then
        launchctl bootout "$domain/$label" 2>/dev/null || true
        n=0
        while running && [ "$n" -lt 50 ]; do
            sleep 0.1
            n=$((n + 1))
        done
        echo "stopped the running synergy-middle"
    fi
}

if [ "$action" = uninstall ]; then
    stop_agent
    if [ -e "$agent" ]; then
        rm -f "$agent"
        echo "removed $agent"
    fi
    if [ -e "$app" ]; then
        rm -rf "$app"
        echo "removed $app"
    fi
    echo "kept $conf"
    if running; then
        echo
        echo "synergy-middle is still running; quit it from its menu bar icon."
    fi
    exit 0
fi

src_app=$(pick "$here/synergy-middle.app") || {
    echo "synergy-middle.app not found next to install-mac.sh" >&2
    exit 1
}
example=$(pick "$here/config.example.yaml" "$here/contrib/config.example.yaml") || {
    echo "config.example.yaml not found next to install-mac.sh" >&2
    exit 1
}
template=$(pick "$here/contrib/macos/$label.plist" \
    "$src_app/Contents/Resources/$label.plist") || {
    echo "$label.plist not found in synergy-middle.app" >&2
    exit 1
}

stop_agent
mkdir -p "$HOME/Applications"
rm -rf "$app"
cp -R "$src_app" "$app"
xattr -dr com.apple.quarantine "$app" 2>/dev/null || true
echo "installed $app"

mkdir -p "$conf_dir"
if [ -e "$conf" ]; then
    echo "kept existing $conf"
else
    # The example is written for Linux; on macOS the Synergy client shares
    # the clipboard itself and the relay refuses clipboard: true.
    sed 's/^clipboard: .*/clipboard: false/' "$example" >"$conf"
    chmod 644 "$conf"
    echo "created $conf"
fi

mkdir -p "$(dirname "$agent")"
sed "s|@PROGRAM@|$program|" "$template" >"$agent"
chmod 644 "$agent"
echo "installed $agent"

echo
if running; then
    echo "Another synergy-middle, not started by this installer, is running."
    echo "Quit it from its menu bar icon; the installed one starts at the next login,"
    echo "or now with:"
    echo "  launchctl bootstrap $domain \"$agent\""
    exit 0
fi
if ! launchctl bootstrap "$domain" "$agent"; then
    echo "launchctl bootstrap failed; synergy-middle starts at the next login" >&2
    exit 1
fi
echo "synergy-middle is running (pointer icon in the menu bar) and starts at"
echo "every login from now on."
echo "Next:"
echo "  1. choose Settings from the menu bar icon and set the Synergy server"
echo "  2. set the server address in your Synergy client to 127.0.0.1"
