#!/bin/sh
# Runs install.sh against a throwaway HOME, laid out like an unpacked release
# archive, with stand-ins for systemctl and pgrep. Touches nothing outside a
# temporary directory.
set -eu

repo=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "${tmp:?}"' EXIT

pkg="$tmp/pkg"
stub="$tmp/stub"
mkdir -p "$pkg" "$stub"
cp "$repo/install.sh" "$repo/contrib/config.example.yaml" \
    "$repo/contrib/synergy-middle.service" "$repo/contrib/synergy-middle.desktop" \
    "$repo/contrib/synergy-middle-settings.desktop" "$repo/contrib/synergy-middle.svg" "$pkg/"
# A copy of perl stands in for the program, so a running "synergy-middle"
# can be started from the installed path and stopped by --uninstall. (sleep
# will not do: coreutils may be one program that goes by its own name.)
cp "$(command -v perl)" "$pkg/synergy-middle"
chmod 755 "$pkg/synergy-middle"
real_pgrep=$(command -v pgrep)

cat >"$stub/systemctl" <<'EOF'
#!/bin/sh
echo "$*" >>"$STUB_LOG"
case $2 in
is-active) [ "${STUB_ACTIVE:-0}" = 1 ] ;;
is-enabled) [ "${STUB_ENABLED:-0}" = 1 ] ;;
*) exit 0 ;;
esac
EOF
cat >"$stub/pgrep" <<EOF
#!/bin/sh
[ "\${STUB_RUNNING:-0}" = 1 ] && exit 0
exec "$real_pgrep" "\$@"
EOF
chmod 755 "$stub/systemctl" "$stub/pgrep"

home="$tmp/home"
log="$tmp/systemctl.log"
bin="$home/.local/bin/synergy-middle"
conf="$home/.config/synergy-middle/config.yaml"
autostart="$home/.config/autostart/synergy-middle.desktop"
menu="$home/.local/share/applications/synergy-middle-settings.desktop"
icon="$home/.local/share/icons/hicolor/scalable/apps/synergy-middle.svg"
unit="$home/.config/systemd/user/synergy-middle.service"
state="$home/.local/state/synergy-middle"

failed=0
check() {
    desc=$1
    shift
    if "$@"; then
        echo "ok   $desc"
    else
        echo "FAIL $desc"
        failed=1
    fi
}

# shellcheck disable=SC2329
not_stopped() {
    ! grep -q -e stop -e kill "$log"
}

run() {
    : >"$log"
    rc=0
    env -u XDG_CONFIG_HOME -u XDG_DATA_HOME -u XDG_STATE_HOME HOME="$home" PATH="$stub:$PATH" \
        STUB_LOG="$log" "$pkg/install.sh" "$@" </dev/null >"$tmp/out" 2>&1 || rc=$?
}

mkdir -p "$home"

run
check "install exits 0" test "$rc" = 0
check "binary installed" test -x "$bin"
check "config created from the example" cmp -s "$conf" "$pkg/config.example.yaml"
check "autostart runs the installed binary" \
    grep -qx "Exec=\"$bin\"" "$autostart"
check "menu entry opens the settings window" \
    grep -qx "Exec=\"$bin\" --settings" "$menu"
check "icon installed for the menu entries" cmp -s "$icon" "$pkg/synergy-middle.svg"
check "autostart names the icon" grep -qx "Icon=synergy-middle" "$autostart"
check "menu entry names the icon" grep -qx "Icon=synergy-middle" "$menu"
check "no unit without --systemd" test ! -e "$unit"
check "systemctl not called without a unit" test ! -s "$log"

echo "upstream: 192.0.2.1:24800" >"$conf"
run
check "existing config kept" grep -qx "upstream: 192.0.2.1:24800" "$conf"

run --systemd
check "--systemd installs the unit" test -f "$unit"
check "unit runs without a tray" \
    grep -qx 'ExecStart=%h/.local/bin/synergy-middle --no-tray' "$unit"
check "--systemd removes autostart" test ! -e "$autostart"
check "--systemd keeps the menu entry" test -f "$menu"
check "--systemd keeps the icon" test -f "$icon"
check "--systemd reloads systemd" grep -qx -- "--user daemon-reload" "$log"

STUB_ENABLED=1 STUB_ACTIVE=1 run
check "running service: install exits 0" test "$rc" = 0
check "running service is disabled" grep -qx -- "--user disable synergy-middle" "$log"
check "running service is not stopped" not_stopped
check "running service keeps its unit file" test -f "$unit"
check "autostart installed" test -f "$autostart"
check "says how to switch" grep -q "systemctl --user stop synergy-middle" "$tmp/out"

STUB_ENABLED=1 run
check "stopped service is disabled" grep -qx -- "--user disable synergy-middle" "$log"
check "stopped service loses its unit file" test ! -e "$unit"

run --systemd
mkdir -p "$state"
echo log >"$state/synergy-middle.log"
"$bin" -e 'sleep 300' &
relay=$!
sleep 0.2
check "the stand-in program runs" kill -0 "$relay"
STUB_ENABLED=1 run --uninstall
stopped=1
if kill -0 "$relay" 2>/dev/null; then
    stopped=0
    kill "$relay"
fi
wait "$relay" 2>/dev/null || true
check "uninstall exits 0" test "$rc" = 0
check "uninstall stops the installed program" test "$stopped" = 1
check "uninstall says it stopped it" grep -q "^stopped synergy-middle ($relay" "$tmp/out"
check "uninstall removes the log and state" test ! -e "$state"
check "uninstall removes the binary" test ! -e "$bin"
check "uninstall removes autostart" test ! -e "$autostart"
check "uninstall removes the menu entry" test ! -e "$menu"
check "uninstall removes the icon" test ! -e "$icon"
check "uninstall removes the unit" test ! -e "$unit"
check "uninstall keeps the config without a terminal to ask on" test -f "$conf"

run --systemd
STUB_ENABLED=1 STUB_ACTIVE=1 run --uninstall
check "uninstall stops a running service" grep -qx -- "--user stop synergy-middle" "$log"

run
run --purge
check "purge exits 0" test "$rc" = 0
check "purge removes the binary" test ! -e "$bin"
check "purge removes the config" test ! -e "$conf"
check "purge removes the empty config folder" test ! -e "$(dirname "$conf")"

run --bogus
check "unknown option exits 2" test "$rc" = 2

exit "$failed"
