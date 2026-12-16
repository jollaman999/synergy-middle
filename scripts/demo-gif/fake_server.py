# Stand-in Synergy server: hello, QINF, then CIAK, CROP, DSOP, CINN and a
# cursor that keeps circling (DMMV at about 1000 Hz), CALV every second.
# When the file COPY_FILE appears, what it names is copied on the server: the
# cursor leaves (COUT), the server takes the clipboard (CCLP), and on the next
# enter (CINN) sends it as DCLP chunks, as a Synergy server does.
# COPY_FILE is a JSON object with any of "text" (plain text), "html" (an HTML
# fragment; give "text" too, the same words without the markup, as a
# Windows server does) and "image" (true: a picture drawn here, sent as a
# bitmap).
# usage: fake_server.py PORT [COPY_FILE]
import json, math, os, socket, struct, sys, threading, time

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


# Synergy's clipboard format ids: UTF-8 text, a UTF-8 HTML fragment, and a
# bitmap (a DIB: BITMAPINFOHEADER and pixels, no BMP file header).
TEXT, HTML, BITMAP = 0, 1, 2


def picture(width=240, height=150):
    """A simple landscape drawn here (sky, sun, two hills) as a 24-bit
    bottom-up BI_RGB DIB."""
    sky, sun, far, near = (0xA8, 0xD8, 0xF0), (0xF6, 0xC4, 0x3B), (0x7F, 0xB0, 0x69), (0x3E, 0x8E, 0x4A)
    stride = (width * 3 + 3) // 4 * 4
    rows = []
    for y in range(height):  # top row first; reversed below
        row = bytearray()
        for x in range(width):
            c = sky
            if (x - 180) ** 2 + (y - 40) ** 2 <= 22 ** 2:
                c = sun
            if y >= 95 - 25 * math.sin(math.pi * x / width):
                c = far
            if y >= 112 + 18 * math.cos(math.pi * x / (width * 0.6)):
                c = near
            row += bytes((c[2], c[1], c[0]))  # BGR
        row += bytes(stride - len(row))
        rows.append(bytes(row))
    pixels = b"".join(reversed(rows))
    # 2835 pixels a metre is 72 dpi, as Synergy writes it.
    header = struct.pack("<IiiHHIIiiII", 40, width, height, 1, 24, 0, len(pixels), 2835, 2835, 0, 0)
    return header + pixels


def clipboard_frames(seq, formats):
    """The clipboard, {format id: bytes}, as DCLP start, data and end chunks."""
    marshalled = struct.pack(">I", len(formats))
    for fid, data in sorted(formats.items()):
        marshalled += struct.pack(">II", fid, len(data)) + data

    def dclp(mark, chunk):
        return frame(b"DCLP" + struct.pack(">BIBI", 0, seq, mark, len(chunk)) + chunk)

    out = dclp(1, str(len(marshalled)).encode())
    for i in range(0, len(marshalled), 512 * 1024):
        out += dclp(2, marshalled[i:i + 512 * 1024])
    return out + dclp(3, b"")


def take_copy():
    """The formats to copy, once, when COPY_FILE has appeared."""
    if not copy_file or not os.path.exists(copy_file):
        return None
    with open(copy_file, encoding="utf-8") as f:
        what = json.load(f)
    os.unlink(copy_file)
    formats = {}
    if "text" in what:
        formats[TEXT] = what["text"].encode()
    if "html" in what:
        formats[HTML] = what["html"].encode()
    if what.get("image"):
        formats[BITMAP] = picture()
    return formats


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
        formats = take_copy() if i % 50 == 0 else None
        if formats:
            seq += 1
            out += frame(b"COUT") + frame(b"CCLP" + struct.pack(">BI", 0, 0))
            out += frame(b"CINN" + struct.pack(">hhIH", x, y, seq, 0)) + clipboard_frames(seq, formats)
            print("copied on the server:", {k: len(v) for k, v in formats.items()}, "seq", seq, flush=True)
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
