[English](README.md) | [한국어](README.ko.md)

# synergy-middle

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
  length + payload). A cursor move is sent at once if the interval since the
  last sent move has passed; otherwise it waits and is replaced by any newer
  move. Any other message (clicks, keys, clipboard, screen enter and leave,
  keep-alive) first releases the waiting move, so clicks land where the
  cursor was shown.
- Client to server: copied unchanged.
- A burst that arrives after a network stall collapses to its newest move, so
  the cursor jumps to where it should be instead of replaying the backlog.
- Adaptive mode (default): every 100 ms the relay reads the unread bytes
  (Recv-Q) on gnome-shell's end of the client's libei socket. It finds that
  socket with `ss -xp` once per connection and then asks the kernel for that
  one socket through NETLINK_SOCK_DIAG, so polling stays cheap.
  A changing interval is itself visible as uneven motion, so the interval
  changes rarely and in fixed steps (1, 2, 3, 4, 6, 8, 12, 16 ms, limited by
  `--min-ms` and `--max-ms`). Once per 5 s window, counting only samples
  taken while the cursor was moving: a backlog in 10% or more of them moves
  one step slower; three windows in a row with no backlog move one step
  faster. Windows with little movement change nothing. Each change is logged.
- Every minute it logs how many moves came in and went out and the current
  interval.

Only plain TCP is supported. With TLS enabled in Synergy the relay cannot read
the stream.

## Build and install

```sh
cargo test
cargo install --path . --root ~/.local
mkdir -p ~/.config/systemd/user
cp contrib/synergy-middle.service ~/.config/systemd/user/
# replace SERVER_HOST in the unit with your Synergy server address
systemctl --user daemon-reload
systemctl --user enable --now synergy-middle
```

Then set the server address in the Synergy client to `127.0.0.1` (port 24800).

To go back, set the server address to the real server again and run
`systemctl --user disable --now synergy-middle`.

## Options

```
--listen ADDR:PORT     where the local Synergy client connects (default 127.0.0.1:24800)
--upstream HOST:PORT   the real Synergy server
--mode adaptive|fixed  adapt the interval to the compositor backlog, or keep it (default adaptive)
--interval-ms MS       starting interval, or the interval in fixed mode (default 4)
--min-ms MS            shortest adaptive interval (default 1)
--max-ms MS            longest adaptive interval (default 16)
--client-process NAME  local Synergy client process (default synergy-core)
--compositor NAME      compositor process that reads the libei socket (default gnome-shell)
```

## Logs

```sh
journalctl --user -u synergy-middle -f
```
