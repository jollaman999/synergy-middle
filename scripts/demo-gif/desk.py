# Drives the headless GNOME Shell through Mutter's D-Bus APIs: one
# RemoteDesktop session with a ScreenCast stream of the monitor (cursor
# drawn in), pointer moves and clicks against that stream, recording the
# stream with GStreamer into ffmpeg, single PNG shots, and the window list
# from the smv-demo@local helper extension.
#   desk.py serve                 hold the sessions, answer on SOCK
#   desk.py CMD ARGS...           send one command to the server
# Commands: move X Y [SECONDS] | click [left|right] | key KEYSYM |
#   keys KEYSYM... (held down in order, then let go, as for Ctrl+V) |
#   shot PATH | rec PATH | stop | windows | movewin TITLE X Y | pos
import json, math, os, socket, subprocess, sys, threading, time

SOCK = "/tmp/desk.sock"
BTN = {"left": 0x110, "right": 0x111}


def serve():
    import dbus
    from dbus.mainloop.glib import DBusGMainLoop
    from gi.repository import GLib

    DBusGMainLoop(set_as_default=True)
    bus = dbus.SessionBus()
    w, h = (int(v) for v in os.environ["SCREEN"].split("x"))

    dc = dbus.Interface(bus.get_object("org.gnome.Mutter.DisplayConfig", "/org/gnome/Mutter/DisplayConfig"),
                        "org.gnome.Mutter.DisplayConfig")
    connector = str(dc.GetCurrentState()[1][0][0][0])

    rd = dbus.Interface(bus.get_object("org.gnome.Mutter.RemoteDesktop", "/org/gnome/Mutter/RemoteDesktop"),
                        "org.gnome.Mutter.RemoteDesktop")
    rd_path = rd.CreateSession()
    rd_obj = bus.get_object("org.gnome.Mutter.RemoteDesktop", rd_path)
    rds = dbus.Interface(rd_obj, "org.gnome.Mutter.RemoteDesktop.Session")
    sid = rd_obj.Get("org.gnome.Mutter.RemoteDesktop.Session", "SessionId",
                     dbus_interface="org.freedesktop.DBus.Properties")
    sc = dbus.Interface(bus.get_object("org.gnome.Mutter.ScreenCast", "/org/gnome/Mutter/ScreenCast"),
                        "org.gnome.Mutter.ScreenCast")
    sc_path = sc.CreateSession({"remote-desktop-session-id": sid})
    scs = dbus.Interface(bus.get_object("org.gnome.Mutter.ScreenCast", sc_path), "org.gnome.Mutter.ScreenCast.Session")
    stream = scs.RecordMonitor(connector, {"cursor-mode": dbus.UInt32(1)})
    node = []
    bus.add_signal_receiver(lambda n: node.append(int(n)), "PipeWireStreamAdded",
                            "org.gnome.Mutter.ScreenCast.Stream", path=stream)
    rds.Start()
    ctx = GLib.MainContext.default()
    deadline = time.monotonic() + 10
    while not node and time.monotonic() < deadline:
        ctx.iteration(False)
        time.sleep(0.01)
    if not node:
        sys.exit("no PipeWire stream")
    print(f"connector {connector} stream {stream} node {node[0]}", flush=True)
    demo = dbus.Interface(bus.get_object("org.smv.Demo", "/org/smv/Demo"), "org.smv.Demo")

    state = {"x": w / 2, "y": h / 2, "rec": None}

    def motion(x, y):
        rds.NotifyPointerMotionAbsolute(stream, float(x), float(y))
        state["x"], state["y"] = x, y

    def gst(sink):
        return ["gst-launch-1.0", "-q", "pipewiresrc", f"path={node[0]}", "do-timestamp=true",
                "keepalive-time=40", "always-copy=true", "!", "videoconvert", "!",
                f"video/x-raw,format=RGB,width={w},height={h}"] + sink

    def handle(line):
        a = line.split()
        cmd = a[0]
        if cmd == "move":
            tx, ty = float(a[1]), float(a[2])
            secs = float(a[3]) if len(a) > 3 else 0
            n = max(1, int(secs * 60))
            x0, y0 = state["x"], state["y"]
            t0 = time.monotonic()
            for i in range(1, n + 1):
                e = 0.5 - 0.5 * math.cos(math.pi * i / n)
                motion(x0 + (tx - x0) * e, y0 + (ty - y0) * e)
                d = t0 + i * secs / n - time.monotonic()
                if d > 0:
                    time.sleep(d)
            return "ok"
        if cmd == "click":
            b = BTN[a[1] if len(a) > 1 else "left"]
            rds.NotifyPointerButton(b, True)
            time.sleep(0.06)
            rds.NotifyPointerButton(b, False)
            return "ok"
        if cmd == "key":
            k = int(a[1], 0)
            rds.NotifyKeyboardKeysym(k, True)
            time.sleep(0.04)
            rds.NotifyKeyboardKeysym(k, False)
            return "ok"
        if cmd == "keys":
            ks = [int(k, 0) for k in a[1:]]
            for k in ks:
                rds.NotifyKeyboardKeysym(k, True)
                time.sleep(0.04)
            for k in reversed(ks):
                rds.NotifyKeyboardKeysym(k, False)
                time.sleep(0.04)
            return "ok"
        if cmd == "pos":
            return f"{state['x']:.0f} {state['y']:.0f}"
        if cmd == "windows":
            return str(demo.Windows())
        if cmd == "movewin":
            title = " ".join(a[1:-2])
            return str(bool(demo.Move(title, int(a[-2]), int(a[-1]))))
        if cmd == "shot":
            r = subprocess.run(gst(["!", "videorate", "!", "pngenc", "snapshot=true", "!", "filesink",
                                    f"location={a[1]}"]), capture_output=True, text=True, timeout=20)
            return "ok" if r.returncode == 0 else "fail " + r.stderr.strip()[-300:]
        if cmd == "rec":
            g = subprocess.Popen(gst(["!", "videorate", "!", "video/x-raw,framerate=25/1", "!", "fdsink", "fd=1"]),
                                 stdout=subprocess.PIPE)
            f = subprocess.Popen(["ffmpeg", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "rgb24",
                                  "-s", f"{w}x{h}", "-r", "25", "-i", "-", "-c:v", "libx264rgb", "-preset",
                                  "ultrafast", "-qp", "0", a[1]], stdin=g.stdout)
            g.stdout.close()
            state["rec"] = (g, f, time.time())
            return f"ok {state['rec'][2]:.3f}"
        if cmd == "stop":
            g, f, t0 = state["rec"]
            t1 = time.time()
            g.send_signal(2)
            try:
                g.wait(10)
            except subprocess.TimeoutExpired:
                g.kill()
            f.wait(30)
            state["rec"] = None
            return f"ok {t0:.3f} {t1:.3f} ffmpeg={f.returncode}"
        return "unknown command"

    try:
        os.unlink(SOCK)
    except FileNotFoundError:
        pass
    srv = socket.socket(socket.AF_UNIX)
    srv.bind(SOCK)
    srv.listen(4)
    motion(state["x"], state["y"])

    while True:
        c, _ = srv.accept()
        with c:
            line = c.makefile().readline().strip()
            try:
                out = handle(line)
            except Exception as e:  # report to the caller and keep serving
                out = f"fail {type(e).__name__}: {e}"
            c.sendall((out + "\n").encode())


def send(args):
    c = socket.socket(socket.AF_UNIX)
    c.connect(SOCK)
    c.sendall((" ".join(args) + "\n").encode())
    return c.makefile().readline().strip()


if __name__ == "__main__":
    if sys.argv[1] == "serve":
        serve()
    else:
        out = send(sys.argv[1:])
        print(out)
        sys.exit(1 if out.startswith(("fail", "unknown")) else 0)
