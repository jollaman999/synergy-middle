#!/bin/sh
# Installs synergy-middle for the current user.
# Works from an unpacked release archive or from a source checkout after
# `cargo build --release`.
#
#   install.sh              start with the desktop session (XDG autostart),
#                           tray icon included
#   install.sh --systemd    start as a systemd user service, without a tray icon
#   install.sh --uninstall  remove everything but the config file
set -eu

usage() {
    echo "usage: $0 [--systemd | --uninstall]"
}

action=autostart
case $# in
0) ;;
1)
    case $1 in
    --systemd) action=systemd ;;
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

here=$(cd "$(dirname "$0")" && pwd)

conf_home=${XDG_CONFIG_HOME:-$HOME/.config}
data_home=${XDG_DATA_HOME:-$HOME/.local/share}
bin_dir="$HOME/.local/bin"
installed_bin="$bin_dir/synergy-middle"
conf="$conf_home/synergy-middle/config.yaml"
autostart="$conf_home/autostart/synergy-middle.desktop"
menu="$data_home/applications/synergy-middle-settings.desktop"
icon="$data_home/icons/hicolor/scalable/apps/synergy-middle.svg"
unit="$conf_home/systemd/user/synergy-middle.service"

pick() {
    for f in "$@"; do
        if [ -f "$f" ]; then
            echo "$f"
            return 0
        fi
    done
    return 1
}

source_file() {
    pick "$here/$1" "$here/contrib/$1" || {
        echo "$1 not found next to install.sh or in contrib/" >&2
        exit 1
    }
}

remove() {
    if [ -e "$1" ]; then
        rm -f "$1"
        echo "removed $1"
    fi
}

install_desktop() {
    mkdir -p "$(dirname "$2")"
    sed "s|^Exec=synergy-middle|Exec=\"$installed_bin\"|" "$1" >"$2"
    chmod 644 "$2"
    echo "installed $2"
}

unit_active() {
    systemctl --user is-active --quiet synergy-middle 2>/dev/null
}

retire_unit() {
    [ -e "$unit" ] || return 0
    if systemctl --user is-enabled --quiet synergy-middle 2>/dev/null; then
        systemctl --user disable synergy-middle || true
    fi
    if unit_active; then
        return 1
    fi
    remove "$unit"
    systemctl --user daemon-reload 2>/dev/null || true
    return 0
}

running() {
    pgrep -x synergy-middle >/dev/null 2>&1
}

if [ "$action" = uninstall ]; then
    unit_left=0
    retire_unit || unit_left=1
    remove "$autostart"
    remove "$menu"
    remove "$icon"
    remove "$installed_bin"
    echo "kept $conf"
    if [ "$unit_left" = 1 ]; then
        echo
        echo "The systemd user service is still running. Stop it and finish with:"
        echo "  systemctl --user stop synergy-middle"
        echo "  $0 --uninstall"
    elif running; then
        echo
        echo "synergy-middle is still running; quit it from its tray icon or log out."
    fi
    exit 0
fi

bin=$(pick "$here/synergy-middle" "$here/target/release/synergy-middle") || {
    echo "synergy-middle binary not found; run cargo build --release first" >&2
    exit 1
}
example=$(source_file config.example.yaml)
was_running=0
if running; then
    was_running=1
fi

mkdir -p "$bin_dir" "$conf_home/synergy-middle"
install -m 755 "$bin" "$installed_bin"
echo "installed $installed_bin"

if [ -e "$conf" ]; then
    echo "kept existing $conf"
else
    install -m 644 "$example" "$conf"
    echo "created $conf"
fi

mkdir -p "$(dirname "$icon")"
install -m 644 "$(source_file synergy-middle.svg)" "$icon"
echo "installed $icon"
install_desktop "$(source_file synergy-middle-settings.desktop)" "$menu"

if [ "$action" = systemd ]; then
    remove "$autostart"
    mkdir -p "$(dirname "$unit")"
    install -m 644 "$(source_file synergy-middle.service)" "$unit"
    echo "installed $unit"
    if ! systemctl --user daemon-reload; then
        echo "systemctl --user daemon-reload failed; run it yourself once a user session is up" >&2
    fi
    echo
    if unit_active; then
        echo "synergy-middle is running; load the new version with:"
        echo "  systemctl --user restart synergy-middle"
    else
        if [ "$was_running" = 1 ]; then
            echo "synergy-middle is running outside systemd; quit it from its tray icon first."
        fi
        echo "Next:"
        echo "  1. set upstream in $conf to your Synergy server"
        echo "     (or run: synergy-middle --settings)"
        echo "  2. systemctl --user enable --now synergy-middle"
        echo "  3. set the server address in your Synergy client to 127.0.0.1"
    fi
    exit 0
fi

install_desktop "$(source_file synergy-middle.desktop)" "$autostart"
unit_left=0
retire_unit || unit_left=1

echo
if [ "$unit_left" = 1 ]; then
    echo "The old systemd user service is still running and will not start at the"
    echo "next login any more. Switch to the tray version now with:"
    echo "  systemctl --user stop synergy-middle"
    echo "  setsid $installed_bin >/dev/null 2>&1 &"
    echo "and run $0 again to remove the old unit file."
elif [ "$was_running" = 1 ]; then
    echo "synergy-middle is running the previous version. Quit it from its tray icon"
    echo "(or log out and in), then start the new one with:"
    echo "  setsid $installed_bin >/dev/null 2>&1 &"
else
    echo "synergy-middle starts with your desktop session from now on."
    echo "Next:"
    echo "  1. open \"synergy-middle settings\" from the application menu"
    echo "     (or run: $installed_bin --settings) and set the Synergy server"
    echo "  2. start it now: setsid $installed_bin >/dev/null 2>&1 &"
    echo "  3. set the server address in your Synergy client to 127.0.0.1"
fi
