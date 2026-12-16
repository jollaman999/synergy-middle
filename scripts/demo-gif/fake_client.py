# Stand-in Synergy client with no display server connection: answers the
# hello with its name and every QINF with a DINF. While the file LATE_FILE
# exists, it answers that many milliseconds late (the client is busy), so the
# relay's adaptive mode, which times these answers, lowers the rate.
# usage: fake_client.py PORT LATE_FILE
import ctypes, os, socket, struct, sys, threading, time

ctypes.CDLL(None).prctl(15, b"fake-client", 0, 0, 0)
port, late_file = int(sys.argv[1]), sys.argv[2]


def frame(payload):
    return struct.pack(">I", len(payload)) + payload


DINF = frame(b"DINF" + struct.pack(">7h", 0, 0, 1920, 1080, 0, 960, 540))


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


def late_ms():
    try:
        with open(late_file) as f:
            return float(f.read().strip() or 0)
    except OSError:
        return 0.0


def answer_later(c, lock, delay):
    time.sleep(delay)
    with lock:
        c.sendall(DINF)


while True:
    try:
        c = socket.create_connection(("127.0.0.1", port))
        c.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        lock = threading.Lock()
        print("connected to the relay", flush=True)
        queries = 0
        for f in frames(c):
            if f.startswith(b"Synergy"):
                name = b"demo-laptop"
                with lock:
                    c.sendall(frame(b"Synergy" + struct.pack(">HH", 1, 6) + struct.pack(">I", len(name)) + name))
            elif f == b"QINF":
                queries += 1
                ms = late_ms()
                if ms > 0:
                    threading.Thread(target=answer_later, args=(c, lock, ms / 1000), daemon=True).start()
                else:
                    with lock:
                        c.sendall(DINF)
                if queries % 200 == 0:
                    print("answered", queries, "late", ms, flush=True)
    except OSError as e:
        print("relay connection:", e, flush=True)
    time.sleep(0.5)
