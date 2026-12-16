#!/bin/bash
# Inside dbus-run-session: settings, pipewire, gnome-shell; then waits.
# shellcheck source=/dev/null
. /v/env.sh
echo "$DBUS_SESSION_BUS_ADDRESS" > /tmp/bus.tmp
# Ubuntu's own defaults (Yaru, Ubuntu Sans, the 26.04 wallpaper, dock and
# AppIndicator extensions) come from the "ubuntu" session mode and the
# ubuntu-settings overrides; only what a fresh login would also have, plus
# the recording helper, is set here.
gsettings set org.gnome.shell enabled-extensions "['smv-demo@local']"
gsettings set org.gnome.shell welcome-dialog-last-shown-version '999'
gsettings set org.gnome.desktop.interface color-scheme prefer-light
gsettings set org.gnome.desktop.session idle-delay 0
gsettings set org.gnome.desktop.screensaver lock-enabled false
pipewire > /tmp/pipewire.log 2>&1 &
sleep 0.5
wireplumber > /tmp/wireplumber.log 2>&1 &
pipewire-pulse > /tmp/pipewire-pulse.log 2>&1 &
sleep 0.5
# A silent output device, so the top bar shows the volume icon as on a
# machine with sound.
pw-cli create-node adapter '{ factory.name=support.null-audio-sink node.name=speakers
  node.description=Speakers media.class=Audio/Sink object.linger=true
  audio.position=[ FL FR ] }' > /tmp/sink.log 2>&1
gnome-shell --wayland --headless --virtual-monitor "$SCREEN" --mode=ubuntu > /tmp/shell.log 2>&1 &
for _ in $(seq 100); do [ -S "$XDG_RUNTIME_DIR"/wayland-0 ] && break; sleep 0.2; done
mv /tmp/bus.tmp /tmp/bus
sleep infinity
