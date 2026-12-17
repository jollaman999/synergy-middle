[한국어](README.ko.md)

# synergy-middle

![GNOME asks once for the clipboard; the tray menu and settings window in adaptive mode, the rate climbing and stepping down with the client; text copied on the server pasted here, and formatted text (bold, colour, a table) and a picture pasted into LibreOffice Writer; then fixed mode at one rate](docs/demo.gif)

Use Synergy with your high-end, high polling rate mouse.

A small relay that runs next to the Synergy client. It passes everything
through unchanged except absolute cursor moves (`DMMV`), of which it forwards
only the newest one per interval.

## Why

Gaming mice report their position 1000 to 8000 times a second. On the
computer they are plugged into, that means lower input latency. Through
Synergy it means the server sends thousands of cursor moves per second to the
other computer, one per report, and the client has to apply every one of
them.

Measured with a Windows server and a GNOME Wayland client:

| Mouse polling rate | Moves the client received | Cursor on the client |
|---|---|---|
| 1000 Hz | about 1,900 per second | moves in visible jumps |
| 8000 Hz | about 3,500 per second | moves in visible jumps |
| 250 Hz | about 500 per second (estimated from the 1000 Hz ratio) | smooth |

Turning the polling rate down fixes the client but gives up the latency you
bought the mouse for, on the server's own screen too. synergy-middle keeps
the mouse at full rate and thins the stream only on the way into the client.
The screen of the client redraws 60 to 144 times a second, so a few hundred
updates per second are all it can show anyway.

Note for Windows servers: with "Enhance pointer precision" turned on, the
cursor traveled a shorter distance at higher polling rates in our setup.
Windows acceleration appears to judge speed from the size of each report.
Turning it off made the pointer speed the same at every polling rate.

## How it works

- Server to client: messages are read as Synergy frames (4-byte big-endian
  length + payload). While the cursor moves, moves go out on a fixed clock,
  one tick per `1 / polling_rate`, and only the newest move since the last
  tick is sent. A move that arrives after a quiet tick goes out at once and
  starts a new clock. On Linux, while a client on the same machine has not
  read what it was sent, moves are held and only the newest goes out once it
  has. Any other message (clicks, keys, clipboard, screen enter and leave,
  keep-alive) first releases the waiting move, so clicks land where the
  cursor was shown.
- Smoothing (on by default): the network sometimes holds moves back and
  delivers several at once, so one tick gets nothing new and the next jumps
  twice as far. While moves come evenly smoothing adds no delay: each tick
  sends the newest move, as with smoothing off. Once moves keep coming
  bunched (a read holding moves of more than one tick, twice within half a
  second), the moves of one read are spread evenly between the previous read
  and this one (at most 1.5 ms per move), and each tick sends the position a
  little behind on that timeline, on the straight line between the moves
  around it. How far behind grows to the spread of a read, at most two ticks
  (2 ms at 1000 Hz), and while it grows the cursor waits instead of going
  back. Half a second after the last bunched read it shrinks back to zero,
  the cursor catching up at most 1/8 faster than it moved. Nothing is
  guessed past the newest move: when the moves stop, the last one goes out
  at most two ticks later than without smoothing. Other messages still
  release the newest move itself first, not a position on the way to it.
  Entering or leaving the screen also forgets the moves so far: the client
  puts the cursor where the server says, so the first move after it goes out
  as itself and at once, not on the line from where the cursor left.
- Client to server: copied unchanged, apart from the clipboard (below).
- A burst that arrives after a network stall collapses to its newest move, so
  the cursor jumps to where it should be instead of replaying the backlog.
- Adaptive mode (the default on every system): every 25 ms while the cursor
  moves, and once a second while it rests, the relay reads the unread
  bytes (Recv-Q) on the desktop's end of the client's input socket: the Wayland
  compositor's end of the libei socket, or without libei the X server's end of
  the client's X connection. Nothing has to be configured: the client is found
  from its TCP connection to the listen port, and the desktop from the process
  listening on `$XDG_RUNTIME_DIR/wayland-N` or `/tmp/.X11-unix/XN`, through
  NETLINK_SOCK_DIAG and /proc (no `ss`, no extra privileges). After that only
  those sockets are queried, so polling stays cheap.
  On Windows and macOS, and on Linux when no such socket is found, the relay
  times the client instead: while the cursor moves it puts a screen info
  query (`QINF`) behind a move at most every 25 ms, one at a time, and takes
  the client's answer (`DINF`) out of the stream, so the server never sees
  it. The client handles messages in order, so an answer that comes 8 ms or
  more late, or a query still open after 8 ms, means it is still busy with
  the moves before and counts as a backlog. Answering changes nothing on the
  client; queries from the server itself are answered to the server as
  before. The signal in use is logged as `adaptive signal: ...` and shown in
  the info window.
  The rate may be any whole number of Hz between `min_polling_rate` and
  `max_polling_rate` (for example 1370 Hz), so it settles on the highest rate
  the desktop takes rather than on the step below it. Samples count only while
  the cursor moves: every 40 of them (1 s of steady motion) are judged, so
  steady motion is judged about once a second and a resting cursor not at all.
  A sample counts as busy only when the one before it saw a backlog too:
  while the cursor moves a sample may catch an event on its way at any rate,
  but a desktop that falls behind keeps a backlog for longer than 25 ms.
  A verdict is busy when 10% or more of its samples saw a backlog. A busy
  verdict lowers the rate by 10% to 25%, more when more samples saw a backlog;
  below 30% it takes two busy verdicts in a row, so one short stall costs
  nothing. A verdict without any backlog raises the rate by 10%. Small steps
  keep a change from showing as a sudden change of pace. After a drop the rate
  rises again only after 3 clean verdicts and stays below the rate that was
  busy for the next 10 verdicts, so it does not swing around the limit. The
  tray shows the rate in use. Rate changes are logged at most once per 5 s;
  the changes in between are summed up in the next line, with the range they
  covered. Each change of the watched client or desktop is logged too.
- Both relay threads (server to client: moves, clicks and keys; client to
  server: keep-alives, screen info and clipboard) ask
  for a higher priority so ticks stay on time while the CPU is busy: on Linux
  SCHED_RR through rtkit, or a lower nice value if realtime is refused; on
  Windows the MMCSS "Games" task; on macOS the Mach time constraint policy
  (the realtime class of audio threads), or the user-interactive QoS class
  if that is refused. The result is logged as
  `thread priority: ...`. On Linux the request goes out in the background,
  so a system bus that does not answer never holds up the relay. The relay
  threads spend at most 10 rtkit requests per 20 s, and when rtkit is busy
  the same thread is asked for again 21 s later. A realtime thread that
  could not sleep for long (a flood of bytes) sleeps a moment every 20 ms;
  one that still reaches RLIMIT_RTTIME goes back to ordinary scheduling
  instead of the process being killed, and that is logged.
- The Synergy client connected to the relay is raised too, so it turns the
  moves into input events without waiting for its turn. On Linux every thread
  of the client gets rtkit's lowest nice value (MinNiceLevel, not realtime),
  when it connects and every 5 s after for threads it starts later. Each
  thread is asked for once, and at most 12 requests per 20 s are spent so
  rtkit's per-user limit (about 25 per 20 s) is left for the sound server. A
  client of another user or on another machine is left alone. On Windows the
  relay and the client process go to the High priority class. On macOS the
  client is left as it is. The result is logged as `client priority: ...`
  (and `process priority: ...` on Windows).
- Every minute it logs how many moves came in and went out and the current
  rate.

Only plain TCP is supported. With TLS enabled in Synergy the relay cannot read
the stream.

## Install

One synergy-middle runs at a time: started again while it runs (at login and
by hand, say), the new one logs `synergy-middle is already running` and exits
with 0. The settings window, the info window and the install window, too,
open only once each; opening one again (from the tray menu, say) brings the
open one to the front.
Clicking the tray icon opens the settings window. On GNOME that takes a
double-click, since a single click there opens the menu; elsewhere the menu is
on the right button. On macOS a click on the menu bar icon opens the menu,
as with other menu bar icons. "Info..." in the menu opens a window with the version and
build commit and what the relay is doing: state, polling rate, connected
clients, thread priority and how long it has run (`synergy-middle --info`
opens it from the command line).

### Linux

Download the archive for your CPU (`uname -m` prints it) from
[Releases](https://github.com/jollaman999/synergy-middle/releases):

| CPU | Archive |
|-----|---------|
| x86_64 | `synergy-middle-vX.Y.Z-x86_64-linux.tar.gz` |
| aarch64 (ARM64) | `synergy-middle-vX.Y.Z-aarch64-linux.tar.gz` |

Both are built against glibc 2.31 and run on Linux desktops from about 2020
on (Ubuntu 20.04, Debian 11 and later). The settings window loads X11,
Wayland and OpenGL from the system when it opens.

```sh
tar xzf synergy-middle-v*-$(uname -m)-linux.tar.gz
cd synergy-middle-v*-$(uname -m)-linux
./install.sh
```

`install.sh` copies the binary to `~/.local/bin`, creates
`~/.config/synergy-middle/config.yaml` from the example if it does not exist
yet, starts synergy-middle at login through
`~/.config/autostart/synergy-middle.desktop`, and adds a "synergy-middle"
entry to the application menu with its icon in
`~/.local/share/icons/hicolor/scalable/apps/synergy-middle.svg`. The entry
starts synergy-middle, or opens its settings when it already runs. Then:

1. Start it once without logging out: `~/.local/bin/synergy-middle &`
2. Open the settings from the tray icon (or the application menu), set
   `upstream` to your Synergy server, for example `192.0.2.10:24800`, and
   save (Save or Ctrl+S; Esc closes the window). Changes apply at once.
   Hover over a setting to see its full description.
3. In the Synergy client, set the server address to `127.0.0.1` (port 24800).

The tray icon uses StatusNotifierItem (KDE, XFCE, Cinnamon, MATE, LXQt, and
GNOME with the AppIndicator extension, which Ubuntu enables by default) and
falls back to an XEmbed tray on X11. Plain GNOME without the extension has no
tray; use the application menu entry there. The icon is a white pointer with
a dot at its lower right: light green while connected, grey while it waits
for the Synergy client, amber when the server cannot be reached, red for an
error in the config file.

`./install.sh --systemd` runs it as a systemd user service without a tray
instead (`systemctl --user enable --now synergy-middle`).
`./install.sh --uninstall` stops synergy-middle and removes it with its log
and state (`~/.local/state/synergy-middle`, recorded traces included); run
in a terminal it asks whether to delete the config file too, and keeps it
when there is no terminal to ask on. `./install.sh --purge` deletes the
config file without asking.
To go back, set the server address in the Synergy client to the real server
again and quit synergy-middle from the tray.

### Windows

Download the archive for your CPU (`$env:PROCESSOR_ARCHITECTURE` in
PowerShell prints `AMD64` or `ARM64`):

| CPU | Archive |
|-----|---------|
| x86_64 (AMD64) | `synergy-middle-vX.Y.Z-x86_64-windows.zip` |
| aarch64 (ARM64) | `synergy-middle-vX.Y.Z-aarch64-windows.zip` |

Unpack it and run `install.ps1` in PowerShell
(`powershell -ExecutionPolicy Bypass -File install.ps1`). It copies the
program to `%LOCALAPPDATA%\Programs\synergy-middle`, creates
`%APPDATA%\synergy-middle\config.yaml` from the example with `clipboard:
false`, starts it at login and
adds a "synergy-middle" Start menu entry with the icon from
`synergy-middle.ico`, which starts it or, when it already runs, opens its
settings. `install.ps1 -Uninstall` stops it and removes it with
its log and state (`%LOCALAPPDATA%\synergy-middle`), and asks whether to
delete the config file too; `install.ps1 -Purge` deletes that without
asking. Adaptive mode is the default here too: with no compositor queue
to read, the relay times the client's answers (see How it works). A config
made by an older install.ps1 says `mode: fixed` and stays fixed until it is
changed.

### macOS

Not tried on a real Mac yet: the macOS build is built, tested and started on
GitHub's macOS runner only (`.github/workflows/macos.yml`).

Download `synergy-middle-vX.Y.Z-aarch64-macos.tar.gz` (Apple silicon) or
`synergy-middle-vX.Y.Z-x86_64-macos.tar.gz` (Intel), then in Terminal:

```sh
tar xzf synergy-middle-v*-macos.tar.gz
cd synergy-middle-v*-macos
sh install-mac.sh
```

`install-mac.sh` copies `synergy-middle.app` to `~/Applications`, creates
`~/Library/Application Support/synergy-middle/config.yaml` from the example
with `clipboard: false` if it does not exist yet, starts synergy-middle at login through
`~/Library/LaunchAgents/io.github.jollaman999.synergy-middle.plist` and starts
it right away: a pointer icon appears in the menu bar. Then choose Settings
from that icon, set `upstream` to your Synergy server, and set the server
address in the Synergy client to `127.0.0.1` (port 24800).
`sh install-mac.sh --uninstall` stops it and removes it with its log
(`~/Library/Logs/synergy-middle`) and state, and asks whether to delete the
config file too; `sh install-mac.sh --purge` deletes that without asking.

The app is not signed by a registered developer. `install-mac.sh` takes the
quarantine flag off the copy it installs, so macOS opens it without asking.
To open the app from the archive yourself instead, right-click it and choose
Open, or run `xattr -dr com.apple.quarantine synergy-middle.app` first.

On macOS:

- Adaptive mode is the default, as everywhere; the relay times the client's
  answers (see How it works).
- `clipboard` may only be `false`: the Synergy client for macOS shares the
  clipboard itself.
- The relay threads get the Mach time constraint policy (see How it works);
  the Synergy client's priority is left alone.

### Install and uninstall from the tray

The program also installs itself, in the same places as the install scripts,
so the binary (on macOS `synergy-middle.app`) is all it needs. Start it and
choose "Install..." in the tray menu: a window lists what goes where (the
program, start at login, the menu entry, the icon, the config file if there is
none yet), Install puts it there, and once the window is closed the relay
starts again from the installed copy. When it is installed the menu offers
"Uninstall..." instead: the window stops the other synergy-middle processes,
removes what was installed and the logs and state, keeps the config file
unless "Also delete the config file" is ticked, and synergy-middle quits once
the window is closed. On Windows the running program cannot be deleted; it is
moved to `%TEMP%` (beside itself when `%TEMP%` is on another drive). Windows
deletes it at the next restart when the uninstall ran as administrator;
otherwise the window says where it went, and the next install or uninstall
deletes it. A systemd user service set up with
`install.sh --systemd` is turned off and its unit removed; uninstall stops a
running one first, install leaves it running. When a folder cannot be
written in, the window
says so and offers "Run as administrator" (pkexec on Linux, the system's
administrator prompt on Windows and macOS). The XEmbed tray has no menu; there
`synergy-middle --setup` opens the window. From the command line,
`synergy-middle --install`, `synergy-middle --uninstall` and
`synergy-middle --uninstall --purge` (the config file too) do the same and
print each step.

### From source

```sh
cargo test
cargo build --release
./install.sh
```

The `Makefile` wraps the same steps; `make` lists the targets:

```sh
make test
make install        # cargo build --release, then ./install.sh
make release        # x86_64 and aarch64 archives and SHA256SUMS in dist/
```

On a Mac, `cargo build --release` builds the program; the app bundle and the
archives are put together by `.github/workflows/macos.yml`, which runs on a
`v*` tag or by hand and keeps them as artifacts.

`make release` runs `scripts/build-release.sh`, which builds the Linux and
Windows binaries for x86_64 and aarch64 with docker from the `Dockerfile`
(BuildKit). `./scripts/build-release.sh linux-aarch64` (or
`make release TARGETS=linux-aarch64`) builds one archive; `linux`, `windows`,
`x86_64` and `aarch64` pick two. aarch64 Linux is cross-built with Debian's
gcc-aarch64-linux-gnu, aarch64 Windows with
[llvm-mingw](https://github.com/mstorsjo/llvm-mingw) at a fixed version and
checksum. To take out only a binary:

```sh
docker build --target linux-x86_64 -o dist/out .      # dist/out/synergy-middle
docker build --target linux-aarch64 -o dist/out .     # dist/out/synergy-middle
docker build --target windows-x86_64 -o dist/out .    # dist/out/synergy-middle.exe
docker build --target windows-aarch64 -o dist/out .   # dist/out/synergy-middle.exe
```

The demo at the top is filmed with `make demo-gif`: it builds the relay and
records `docs/demo.gif`, and `docs/demo.ko.gif` for the Korean README with
the desktop and captions in Korean, in a throwaway Ubuntu 26.04 GNOME
container (light Yaru theme, Ubuntu Dock, the tray in the top bar, the
desktop portal for the clipboard, a text editor and LibreOffice Writer to
paste text, HTML and a picture into) from `scripts/demo-gif/`, so every new take
shows the same desktop. `make demo-gif DEMO_LANGS=en` films the first only.

`linux` and `windows` still work as names of the x86_64 stages.
`make docker-linux-aarch64` and the other `docker-*` targets of the `Makefile`
run the same commands.

## Configuration

`~/.config/synergy-middle/config.yaml` (or `$XDG_CONFIG_HOME/synergy-middle/config.yaml`;
on Windows `%APPDATA%\synergy-middle\config.yaml`, on macOS
`~/Library/Application Support/synergy-middle/config.yaml`):

```yaml
upstream: 192.0.2.10:24800     # required: your Synergy server, HOST:PORT
listen: 127.0.0.1:24800        # where the local Synergy client connects, IP:PORT
mode: adaptive                 # adaptive | fixed
polling_rate: 1000             # most cursor moves per second sent to the client;
                               # the starting rate in adaptive mode
min_polling_rate: 250          # range for adaptive mode (adaptive only)
max_polling_rate: 8000
smoothing: true                # true | false, spread moves evenly when they come bunched
clipboard: true                # true | false, share the clipboard (Linux only)
language: auto                 # auto | en | ko | ja | zh-CN | zh-TW | de | fr | es
update: notify                 # notify | off, look for new releases once a day
```

Rates are in Hz and must be one of 125, 250, 500, 1000, 2000, 4000, 8000.
Like a mouse polling rate, `polling_rate: 1000` passes at most 1000 cursor
moves a second; of the moves that arrive in between only the newest is sent.
In adaptive mode `min_polling_rate <= polling_rate <= max_polling_rate` must
hold, and the rate in use moves to any whole number of Hz in that range; in
fixed mode the range keys are not allowed.

`smoothing: true` (the default) spreads moves that the network delivers
bunched up evenly over the ticks they belong to, so the cursor keeps an even
pace. Only while moves come bunched does it hold the cursor back, by up to
two ticks (2 ms at 1000 Hz); while they come evenly there is no delay.
`smoothing: false` sends only the newest move on each tick. Only `true` and
`false` are accepted.

`clipboard: true` (the default on Linux) shares the clipboard; see Clipboard
below. On Windows and macOS the Synergy client shares the clipboard itself,
so there the key may only be `false` and is `false` by default.

`language: auto` (the default) shows the tray and the settings window in the
system language; see Language below.

`update: notify` (the default) looks for a new release a minute after the
relay starts and then once a day, and offers it; `update: off` looks only
when asked in the info window. See Updates below.

Every key except `upstream` is optional. Changes are applied as soon as the
file is saved. An unknown key or a value outside the allowed lists stops the
start with a message naming it; while running, the previous settings stay in
use until the file is fixed.

Command line options override the file:

```
--config FILE              YAML config file to read
--listen IP:PORT           where the local Synergy client connects (default 127.0.0.1:24800)
--upstream HOST:PORT       the real Synergy server (required, here or in the file)
--mode adaptive|fixed      follow the desktop backlog, or keep one rate (default adaptive)
--polling-rate HZ          most cursor moves per second sent to the client;
                           the starting rate in adaptive mode (default 1000)
--min-polling-rate HZ      lowest rate adaptive mode may pick (default 250)
--max-polling-rate HZ      highest rate adaptive mode may pick (default 8000)
--smoothing true|false     spread bunched up moves evenly, up to two ticks later (default true)
--clipboard true|false     share the clipboard through the desktop portal (default true; Windows, macOS: false only)
--trace FILE               record a timing trace to FILE (see Trace below)
--language LANG            language of the tray and the settings window (default auto)
--update notify|off        look for new releases by itself, or only when asked (default notify)
--version                  print the version
```

## Clipboard

On GNOME Wayland a program without a window cannot reach the clipboard, and
the Synergy client there cannot either, so copy and paste between the server
and this computer does not work on its own. With `clipboard: true` (the
default on Linux) the relay does it through the desktop portal (the
RemoteDesktop session's Clipboard, the way remote desktop tools do):

- Text, HTML and images, both ways. Images travel as BMP between Synergy
  computers and are offered as PNG on this desktop.
- Only the clipboard pasted with Ctrl+V; the portal does not offer the primary
  selection pasted with the middle button.
- The server's clipboard size limit applies (Synergy's default is 3 MB; a
  limit above 64 MB is taken as 64 MB); anything larger is not sent and the
  log says so.
- The first time the relay starts, GNOME asks for permission to share the
  clipboard (a remote desktop dialog: switch on Allow Remote Interaction, which
  Share waits for, then press Share; once). The permission is kept
  in `~/.local/state/synergy-middle/portal-token`, so later starts ask
  nothing. Stopping the session from GNOME's top bar is respected: it stays
  off until "Reconnect clipboard" is chosen in the tray menu.
- Files are not shared: the Synergy server does not send files through the
  clipboard, which needs Synergy's own file transfer on both sides.

While the desktop clipboard is ready, the relay takes the clipboard over both
ways: the server's clipboard goes to the desktop instead of the Synergy client,
and the client's own clipboard messages, which could only carry an empty or
old clipboard on such a desktop, are dropped. A copy made here is announced to
the server at once and sent when the cursor leaves this screen, as a Synergy
client does. What the server sent is not sent back when another program (a
remote desktop tool, for instance) copies it on this desktop. The tray
tooltip shows the state: `Clipboard: ready`, `waiting for permission`,
`off`, or `stopped: ...` with the reason. With `clipboard: false`, or while
the desktop clipboard is not ready, every byte passes unchanged as before.

## Updates

With `update: notify` the relay asks GitHub for the project's latest release
(`api.github.com/repos/jollaman999/synergy-middle/releases/latest`, no
account or token) a minute after it starts and then once a day. A newer
release shows up as "Update to vX.Y.Z" in the tray menu, as a line in the tray
tooltip and in the info window, which also has "Check for updates" (this
works with `update: off` too, and without a tray). Nothing is downloaded until
"Update to vX.Y.Z" or "Install vX.Y.Z" is chosen. A failed check is one line
in the log; the same failure again is logged once a day.

Installing downloads the release archive for this system
(`synergy-middle-vX.Y.Z-ARCH-OS.tar.gz`, `.zip` on Windows) and the release's
`SHA256SUMS` into `update/` in the state folder, refuses an archive whose
SHA-256 differs from its line there, and takes only the program out of it
(on macOS, when it runs from `synergy-middle.app`, the whole app bundle, so its
`Info.plist` and signature match the new program). The program then replaces
the running one in place: on Linux a new file beside it is renamed over it, on
macOS the new bundle is unpacked beside the old one and renamed over it, on
Windows the running file is moved aside to `synergy-middle.old.exe` (removed
at the next start). The relay ends the way
Quit does (the tray and the clipboard session are closed, and a settings or
info window opened from the tray) and the new version starts with the same options: on Linux
and macOS in the same process, so a systemd service or the login session
keeps following it. A program in a folder the user cannot write to (for
instance `/usr/bin`) is not touched; the tooltip says why, and it is updated
the way it was installed. The SHA-256 guards against a broken download; there
is no signature check, so the update is only as trustworthy as the project's
GitHub releases. Only the program is replaced: the config file, the desktop
entries and the service file stay as they are, and on macOS only
`synergy-middle.app/Contents/MacOS/synergy-middle` changes (the app's
`Info.plist` keeps its old version).

`SYNERGY_MIDDLE_UPDATE_URL` replaces the GitHub address, for tests and
debugging only (with it set, plain `http://` is accepted).

## Language

The tray menu, its tooltip, the settings window and the info window come up
in the system language: on Linux the first of `LC_ALL`, `LC_MESSAGES` and
`LANG` that is set to something other than `C` or `POSIX`, on Windows the
display language, on macOS the same variables when set (a terminal sets
them) and else the first preferred language in System Settings. English, Korean, Japanese, Simplified and Traditional
Chinese, German, French and Spanish are available; any other language gets
English. Chinese for Taiwan, Hong Kong and Macau gets Traditional Chinese, the
rest Simplified.

The `language` list under General at the top of the settings window,
`language: ko` in the config file, or `--language ko` picks a language
whatever the system runs in; `auto` (the default, "System" in the list) follows the system. The values
are `auto`, `en`, `ko`, `ja`, `zh-CN`, `zh-TW`, `de`, `fr` and `es`; anything
else is an error that lists them. A language picked in the window is saved at
once when nothing else is edited (else with Save), and the window and the tray
change at once. The log, the config file, its keys and the errors from it stay
in English.

Korean, Japanese and Chinese need a font the settings window does not bring
along. It uses one installed on the system: the one fontconfig picks for the
language, or else Noto Sans CJK, Nanum Gothic, IPA Gothic, WenQuanYi, AR PL
UMing or Droid Sans Fallback where distributions put them; on Windows Malgun
Gothic, Yu Gothic, Microsoft YaHei or Microsoft JhengHei; on macOS Apple SD
Gothic Neo, Hiragino, Heiti or Arial Unicode. Without one the
window is shown in English and the log says so; on Debian and Ubuntu
`sudo apt install fonts-noto-cjk` adds one. The tray needs no font of its own,
the desktop draws it.

## Logs

The settings window shows the last 500 lines of the log below the settings,
as the Synergy window does. It follows new lines while scrolled to the bottom;
select text or use Copy to copy it. Each line in the log file starts with the
local time it was written, as `[2026-12-15T21:40:02.123] `; stderr and the
journal get the lines without it. The window shows no file paths: the relay
logs where its config file and its log file are when it starts
(`settings from ...`, `log file: ...`), and the settings window logs the
config file it edits (`settings window: ...`).

On Linux the log is written to `$XDG_STATE_HOME/synergy-middle/synergy-middle.log`
(`~/.local/state/...` when `XDG_STATE_HOME` is not set); past 1 MB it moves to
`synergy-middle.log.1`. It also still goes to stderr, so the journal keeps it:
GNOME tags what it starts from autostart as `synergy-middle.desktop`, and the
systemd service and a manual start as `synergy-middle`.

```sh
journalctl --user -t synergy-middle.desktop -t synergy-middle -f
```

On Windows the log is `%LOCALAPPDATA%\synergy-middle\synergy-middle.log`; past
1 MB it moves to `synergy-middle.log.1`. Started from a console, `--help`,
`--version` and setting errors print there; the prompt may come back before
the output, as with any windowed program.

On macOS the log is `~/Library/Logs/synergy-middle/synergy-middle.log`, where
the Console app lists it; past 1 MB it moves to `synergy-middle.log.1`. The
lock files and `status.json` of the info window are in
`~/Library/Application Support/synergy-middle/`. When `XDG_CONFIG_HOME` or
`XDG_STATE_HOME` is set in the environment synergy-middle runs in, the config
file, or the log and the rest, go under it as on Linux; launchd sets neither
for the login item.

## Trace

When the cursor feels uneven, a trace shows where it comes from: moves
arriving from the server in clumps, the desktop falling behind, or the
relay's own clock. Choose "Record trace" in the tray menu (on an XEmbed tray,
middle-click the icon) and choose it again to stop, or start with
`--trace FILE`. From the tray the file is
`$XDG_STATE_HOME/synergy-middle/trace-<UTC time>.tsv` (`~/.local/state/...`
when `XDG_STATE_HOME` is not set; on Windows
`%LOCALAPPDATA%\synergy-middle\`, on macOS
`~/Library/Application Support/synergy-middle/`); the path is shown in the
log and the tray tooltip. A trace stops by itself at 50 MB, about 10 minutes at
3500 moves a second.

A trace holds timing only: when each read from the server arrived and how
many moves were in it, how late each move left after its tick, moves held
for a client that had not read the last one, adaptive samples and rate
changes. Mouse buttons, the wheel and other messages are recorded by their
4-letter code alone. Keyboard messages are left out entirely, since even their
timing shows the rhythm of typing, and no clipboard contents or cursor
positions are written.

`scripts/trace-summary.py` (in the release archives and the source tree,
Python 3 standard library only)
prints the gaps between reads, moves per read, how late moves left, and how
often the desktop had a backlog:

```sh
python3 scripts/trace-summary.py ~/.local/state/synergy-middle/trace-*.tsv
```
