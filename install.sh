#!/bin/sh
# Installs synergy-middle for the current user.
# Works from an unpacked release archive or from a source checkout after
# `cargo build --release`.
#
#   install.sh              start with the desktop session (XDG autostart),
#                           tray icon included
#   install.sh --systemd    start as a systemd user service, without a tray icon
#   install.sh --uninstall  stop it and remove it with its log and state;
#                           asks whether to delete the config file too
#                           (kept when there is no terminal to ask on)
#   install.sh --purge      the same, and delete the config file without asking
set -eu

usage() {
    echo "usage: $0 [--systemd | --uninstall | --purge]"
}

action=autostart
case $# in
0) ;;
1)
    case $1 in
    --systemd) action=systemd ;;
    --uninstall) action=uninstall ;;
    --purge) action=purge ;;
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
menu="$data_home/applications/synergy-middle.desktop"
# The menu entry's name before 0.4.3, which opened the settings window.
old_menu="$data_home/applications/synergy-middle-settings.desktop"
icon="$data_home/icons/hicolor/scalable/apps/synergy-middle.svg"
unit="$conf_home/systemd/user/synergy-middle.service"
state_dir="${XDG_STATE_HOME:-$HOME/.local/state}/synergy-middle"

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

# This user's processes that run the installed binary: the relay and its
# settings or info window.
installed_pids() {
    for pid in $(pgrep -x -u "$(id -u)" synergy-middle 2>/dev/null); do
        exe=$(readlink "/proc/$pid/exe" 2>/dev/null) || continue
        case $exe in
        "$installed_bin" | "$installed_bin (deleted)") echo "$pid" ;;
        esac
    done
}

stop_installed() {
    pids=$(installed_pids)
    [ -n "$pids" ] || return 0
    # shellcheck disable=SC2086
    kill $pids 2>/dev/null || true
    n=0
    while [ "$n" -lt 50 ]; do
        left=
        for pid in $pids; do
            if kill -0 "$pid" 2>/dev/null; then
                left="$left $pid"
            fi
        done
        [ -n "$left" ] || break
        sleep 0.1
        n=$((n + 1))
    done
    if [ -n "$left" ]; then
        # shellcheck disable=SC2086
        kill -9 $left 2>/dev/null || true
    fi
    echo "stopped synergy-middle ($(printf '%s' "$pids" | tr '\n' ' '))"
}

# True when the config file should go: always with --purge, else when the
# answer on the terminal is yes.
delete_config() {
    [ "$action" = purge ] && return 0
    [ -t 0 ] || return 1
    printf 'Also delete the config file %s? [y/N] ' "$conf"
    read -r answer || return 1
    case $answer in
    y | Y | yes | Yes | YES) return 0 ;;
    *) return 1 ;;
    esac
}

running() {
    pgrep -x synergy-middle >/dev/null 2>&1
}

if [ "$action" = uninstall ] || [ "$action" = purge ]; then
    if [ -e "$unit" ] && unit_active; then
        systemctl --user stop synergy-middle || true
        echo "stopped the systemd user service"
    fi
    unit_left=0
    retire_unit || unit_left=1
    stop_installed
    remove "$autostart"
    remove "$menu"
    remove "$icon"
    remove "$installed_bin"
    if [ -d "$state_dir" ]; then
        rm -rf "${state_dir:?}"
        echo "removed $state_dir (log, status, recorded traces)"
    fi
    if [ -e "$conf" ]; then
        if delete_config; then
            remove "$conf"
            rmdir "$(dirname "$conf")" 2>/dev/null || true
        else
            echo "kept $conf"
        fi
    fi
    if [ "$unit_left" = 1 ]; then
        echo
        echo "The systemd user service did not stop. Stop it and finish with:"
        echo "  systemctl --user stop synergy-middle"
        echo "  $0 --uninstall"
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
# An icon cache left in the theme folder by other programs hides an icon it
# does not list: rebuild it, or mark it out of date.
theme="$data_home/icons/hicolor"
if [ -f "$theme/icon-theme.cache" ]; then
    gtk-update-icon-cache --force --ignore-theme-index --quiet "$theme" 2>/dev/null \
        || touch "$theme"
fi
install_desktop "$(source_file synergy-middle-menu.desktop)" "$menu"
rm -f "$old_menu"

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
    echo "  1. start it now: open \"synergy-middle\" from the application menu"
    echo "     (or run: setsid $installed_bin >/dev/null 2>&1 &)"
    echo "  2. open it again (or its tray icon) for the settings; set the Synergy server"
    echo "  3. set the server address in your Synergy client to 127.0.0.1"
fi
