#!/bin/bash
# PID 1 of the container: a stand-in system bus, then a session bus with
# pipewire, wireplumber and a headless GNOME Shell (Ubuntu session mode)
# on a virtual monitor.
# shellcheck source=/dev/null
. /v/env.sh
mkdir -p "$HOME"/Desktop "$XDG_RUNTIME_DIR" "$HOME"/.config/synergy-middle \
  "$HOME"/.local/share/gnome-shell/extensions "$HOME"/.local/share/applications \
  "$HOME"/.config/libreoffice/4/user
chmod 700 "$XDG_RUNTIME_DIR"
cp -r /v/ext/smv-demo@local "$HOME"/.local/share/gnome-shell/extensions/
cp /v/config.yaml "$HOME"/.config/synergy-middle/config.yaml
cp /v/writer.xcu "$HOME"/.config/libreoffice/4/user/registrymodifications.xcu
# A writable copy: the relay tidies files next to its own binary.
mkdir -p "$HOME"/bin
cp /opt/synergy-middle "$HOME"/bin/synergy-middle
# Launchers for the stock dock favorites whose icons Yaru ships (Firefox,
# Thunderbird and the App Center are snaps and cannot run here). They are
# never started; they only put the stock icons in the dock. LibreOffice
# Writer is installed and keeps its own launcher.
dock() {
  printf '[Desktop Entry]\nType=Application\nName=%s\nIcon=%s\nExec=true\n' "$2" "$3" \
    > "$HOME/.local/share/applications/$1"
}
dock org.gnome.Rhythmbox3.desktop Rhythmbox org.gnome.Rhythmbox3
dock snap-store_snap-store.desktop "App Center" app-center
dock org.gnome.Yelp.desktop Help org.gnome.Yelp
# The relay's icon and settings launcher, as install.sh puts them, when
# record.sh found the repo's contrib folder.
if [ -d /contrib ]; then
  mkdir -p "$HOME"/.local/share/icons/hicolor/scalable/apps
  cp /contrib/synergy-middle.svg "$HOME"/.local/share/icons/hicolor/scalable/apps/
  sed "s|^Exec=synergy-middle|Exec=$HOME/bin/synergy-middle|" /contrib/synergy-middle-settings.desktop \
    > "$HOME"/.local/share/applications/synergy-middle-settings.desktop
fi
dbus-daemon --config-file=/v/sysbus.conf --fork --nopidfile
export DBUS_SYSTEM_BUS_ADDRESS=unix:path=/tmp/sysbus
exec dbus-run-session -- bash /v/session.sh
