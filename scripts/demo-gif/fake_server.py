# Stand-in Synergy server: hello, QINF, then CIAK, CROP, DSOP, CINN and a
# cursor that keeps circling (DMMV at about 1000 Hz), CALV every second.
# When the file COPY_FILE appears, its text is copied on the server: the
# cursor leaves (COUT), the server takes the clipboard (CCLP), and on the next
# enter (CINN) sends it as DCLP chunks, as a Synergy server does.
# usage: fake_server.py PORT [COPY_FILE]
import math, os, socket, struct, sys, threading, time

port = int(sys.argv[1])
copy_file = sys.argv[2] if len(sys.argv) > 2 else None


def frame(payload):
    return struct.pack(">I", len(payload)) + payload


def frames(c):
    buf = b""
    while True:
        chunk = c.recv(65536)
        if not chunk:
            return
        buf += chunk
        while len(buf) >= 4:
            n = struct.unpack(">I", buf[:4])[0]
            if len(buf) < 4 + n:
                break
            yield buf[4:4 + n]
            buf = buf[4 + n:]


def clipboard_frames(seq, text):
    """The text clipboard (id 0) as DCLP start, data and end chunks."""
    data = text.encode()
    marshalled = struct.pack(">III", 1, 0, len(data)) + data

    def dclp(mark, chunk):
        return frame(b"DCLP" + struct.pack(">BIBI", 0, seq, mark, len(chunk)) + chunk)

    return dclp(1, str(len(marshalled)).encode()) + dclp(2, marshalled) + dclp(3, b"")


def take_copy():
    """The text to copy, once, when COPY_FILE has appeared."""
    if not copy_file or not os.path.exists(copy_file):
        return None
    with open(copy_file, encoding="utf-8") as f:
        text = f.read().strip()
    os.unlink(copy_file)
    return text


def reader(c, got):
    for f in frames(c):
        tag = f[:7] if f.startswith(b"Synergy") else f[:4]
        got.append(tag)


def serve(c):
    c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
    c.sendall(frame(b"Synergy" + struct.pack(">HH", 1, 6)))
    got = []
    threading.Thread(target=reader, args=(c, got), daemon=True).start()
    for _ in range(100):
        if got:
            break
        time.sleep(0.05)
    print("hello from client:", got, flush=True)
    c.sendall(frame(b"QINF"))
    time.sleep(0.2)
    c.sendall(frame(b"CIAK") + frame(b"CROP") + frame(b"DSOP" + struct.pack(">I", 0)))
    seq = 1
    c.sendall(frame(b"CINN" + struct.pack(">hhIH", 960, 540, seq, 0)))
    print("entered, client said:", got, flush=True)
    t0 = time.monotonic()
    next_calv = t0 + 1
    i = 0
    while True:
        now = time.monotonic()
        a = (now - t0) * 2.0
        x = int(960 + 400 * math.cos(a))
        y = int(540 + 250 * math.sin(a))
        out = frame(b"DMMV" + struct.pack(">hh", x, y))
        if now >= next_calv:
            out += frame(b"CALV")
            next_calv += 1
        text = take_copy() if i % 50 == 0 else None
        if text is not None:
            seq += 1
            out += frame(b"COUT") + frame(b"CCLP" + struct.pack(">BI", 0, 0))
            out += frame(b"CINN" + struct.pack(">hhIH", x, y, seq, 0)) + clipboard_frames(seq, text)
            print("copied on the server:", repr(text), "seq", seq, flush=True)
        c.sendall(out)
        i += 1
        # about 1000 moves a second
        target = t0 + i / 1000
        d = target - time.monotonic()
        if d > 0:
            time.sleep(d)


s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(("127.0.0.1", port))
s.listen(4)
print("listening", port, flush=True)
while True:
    c, _ = s.accept()
    print("relay connected", flush=True)
    try:
        serve(c)
    except OSError as e:
        print("connection ended:", e, flush=True)
    c.close()
