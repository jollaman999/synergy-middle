# Inside the container: plays the demo through desk.py and records it.
# Writes OUT/take.mkv and OUT/marks.txt ("NAME SECONDS [VALUES]", seconds
# from the first recorded frame); post.py cuts the waits out by the marks.
# Points inside the windows are offsets from the window's frame (see
# layout.py); the windows are found through the helper extension.
# usage: scene.py OUT
import json, os, re, subprocess, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import desk
from layout import L

OUT = sys.argv[1]
LOG = os.path.expanduser("~/.local/state/synergy-middle/synergy-middle.log")
LATE = "/tmp/late"
RATE_RE = re.compile(r"polling rate ([0-9]+)Hz -> ([0-9]+)Hz")
SETTINGS = "synergy-middle settings"
INFO = "synergy-middle info"
LATE_MS = int(os.environ.get("LATE_MS", "20"))
LATE_SECS = float(os.environ.get("LATE_SECS", "2.5"))
RISE_TO = int(os.environ.get("RISE_TO", "2000"))
DOWN_TIMEOUT = float(os.environ.get("DOWN_TIMEOUT", "45"))
UP_TIMEOUT = float(os.environ.get("UP_TIMEOUT", "90"))

marks = []
t_rec = None


def d(*args):
    out = desk.send([str(a) for a in args])
    if out.startswith(("fail", "unknown")):
        raise RuntimeError(f"desk {args}: {out}")
    return out


def mark(name, *vals):
    marks.append((name, time.time() - t_rec, vals))
    print(f"{marks[-1][1]:6.2f} {name} {' '.join(map(str, vals))}", flush=True)


def fail(why):
    mark("fail", why)
    stop()
    sys.exit("scene: " + why)


def window(title):
    for w in json.loads(d("windows")):
        if w["title"] == title:
            return w
    return None


def wait_window(title, present=True, timeout=15):
    end = time.time() + timeout
    while time.time() < end:
        w = window(title)
        if (w is not None) == present:
            return w
        time.sleep(0.1)
    fail(f"window {title!r} {'did not open' if present else 'still open'}")


def at(w, key, secs):
    dx, dy = L[key]
    d("move", w["x"] + dx, w["y"] + dy, secs)


def lines():
    with open(LOG, errors="replace") as f:
        return f.read().splitlines()


def wait_log(pattern, since, timeout):
    rx = re.compile(pattern)
    end = time.time() + timeout
    while time.time() < end:
        for line in lines()[since:]:
            if rx.search(line):
                return line
        time.sleep(0.2)
    return None


def wait_rate(since, direction, goal, timeout):
    """The first rate line after `since` that reaches `goal` going `direction`."""
    end = time.time() + timeout
    while time.time() < end:
        for line in lines()[since:]:
            m = RATE_RE.search(line)
            if not m:
                continue
            a, b = int(m.group(1)), int(m.group(2))
            if (direction == "down" and b <= goal) or (direction == "up" and b >= goal):
                return a, b
        time.sleep(0.2)
    return None


def last_rate():
    for line in reversed(lines()):
        m = RATE_RE.search(line)
        if m:
            return int(m.group(2))
    return None


def tray_menu(secs):
    d("move", *L["tray"], 0.7)
    d("click")
    time.sleep(secs)
    d("key", "0xff1b")
    d("move", *L["park"], 0.5)


def stop():
    out = d("stop").split()
    t0, t1 = float(out[1]), float(out[2])
    # Frames recorded, at 25 a second, against the wall time recorded: the
    # difference is the startup delay before the first frame.
    r = subprocess.run(["ffprobe", "-v", "error", "-count_packets", "-select_streams", "v:0", "-show_entries",
                        "stream=nb_read_packets", "-of", "csv=p=0", f"{OUT}/take.mkv"],
                       capture_output=True, text=True)
    frames = int(r.stdout.strip() or 0)
    lag = (t1 - t0) - frames / 25
    with open(f"{OUT}/marks.txt", "w") as f:
        for name, t, vals in marks:
            f.write(" ".join([name, f"{t - lag:.2f}", *map(str, vals)]) + "\n")
    print(f"recorded {frames} frames, startup lag {lag:.2f}s", flush=True)


try:
    os.unlink(LATE)
except FileNotFoundError:
    pass
d("move", *L["park"])
time.sleep(0.5)
t_rec = float(d("rec", f"{OUT}/take.mkv").split()[1])
time.sleep(1.5)
mark("start")
d("move", *L["tray"], 0.8)
d("click")
time.sleep(2.2)                                  # menu: Connected, 1000 Hz
mark("menu_fixed")
d("move", *L["menu_settings"], 0.5)
time.sleep(0.2)
d("click")
w = wait_window(SETTINGS)
time.sleep(0.3)
mark("settings_open", w["x"], w["y"], w["w"], w["h"])
d("move", *L["park"], 0.6)
time.sleep(1.8)                                  # form above, live log below
mark("settings")
w = window(SETTINGS)
at(w, "mode_combo", 0.6)
time.sleep(0.15)
d("click")
time.sleep(0.6)                                  # combo open
at(w, "mode_adaptive", 0.35)
time.sleep(0.25)
d("click")
time.sleep(1.2)                                  # adaptive: min/max appear
n = len(lines())
at(w, "save", 0.5)
time.sleep(0.25)
d("click")
if not wait_log(r"settings applied: mode fixed -> adaptive", n, 5):
    fail("no 'settings applied' in the log")
if not wait_log(r"adaptive signal: round trip to the Synergy client", n, 15):
    fail("no round trip signal in the log")
d("move", *L["park"], 0.6)
mark("saved")
r = wait_rate(n, "up", 1001, 15)
if not r:
    fail("no rate rise after the save")
time.sleep(3.0)                                  # the panel reads the log every 0.5 s
mark("rising", *r)
# Quick answers: let it climb further before the client falls behind.
r = wait_rate(n, "up", RISE_TO, 30)
if not r:
    fail(f"rate not up to {RISE_TO} Hz")
time.sleep(1.5)
mark("risen", *r)

n = len(lines())
start_hz = last_rate()
with open(LATE, "w") as f:
    f.write(str(LATE_MS))
mark("late_on", start_hz)
# Late for a moment only, so the rate drops part of the way rather than
# all the way to min_polling_rate.
time.sleep(LATE_SECS)
os.unlink(LATE)
mark("late_shown")
goal = start_hz * 3 // 4
r = wait_rate(n, "down", goal, DOWN_TIMEOUT)
if not r:
    fail(f"rate not down to {goal} Hz in {DOWN_TIMEOUT}s")
n = len(lines())
time.sleep(1.5)
mark("down", *r)
tray_menu(2.0)                                   # menu: the lower rate
mark("late_off")
time.sleep(2.0)
mark("calm_shown")
low = last_rate()
goal = min(low * 3 // 2, 8000)
r = wait_rate(n, "up", goal, UP_TIMEOUT)
if not r:
    fail(f"rate not up to {goal} Hz in {UP_TIMEOUT}s")
time.sleep(1.5)
mark("up", *r)
time.sleep(0.5)
w = window(SETTINGS)
at(w, "close", 0.8)
time.sleep(0.2)
d("click")
wait_window(SETTINGS, present=False)
d("move", *L["park"], 0.6)
time.sleep(1.2)
mark("closed")
d("move", *L["tray"], 0.8)
d("click")
time.sleep(0.8)
mark("info_menu")
d("move", *L["menu_info"], 0.5)
time.sleep(0.2)
d("click")
w = wait_window(INFO)
mark("info", w["x"], w["y"], w["w"], w["h"])
d("move", *L["park_info"], 0.6)
time.sleep(3.0)                                  # the version and the live state
mark("end")
stop()
