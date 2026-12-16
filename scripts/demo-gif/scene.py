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
COPY = "/tmp/copy"
RATE_RE = re.compile(r"polling rate ([0-9]+)Hz -> ([0-9]+)Hz")
LANG = os.environ.get("DEMO_LANG", "en")
# Window titles are the relay's, in the take's language; GNOME's dialog,
# the text editor and Writer are found by their window class.
SETTINGS = {"en": "synergy-middle settings", "ko": "synergy-middle 설정"}[LANG]
INFO = {"en": "synergy-middle info", "ko": "synergy-middle 정보"}[LANG]
DIALOG = "xdg-desktop-portal-gnome"
EDITOR = "org.gnome.TextEditor"
WRITER = "libreoffice-writer"
# What the fake Synergy server copies: a line of text, then formatted text
# as an HTML fragment with the same words as plain text. The picture copied
# after it is drawn by fake_server.py.
COPIED = {"en": "Copied on the Synergy server", "ko": "Synergy 서버에서 복사한 글"}[LANG]
ROWS = {"en": [("Mode", "Rate"), ("adaptive", "250-8000 Hz"), ("fixed", "1000 Hz")],
        "ko": [("모드", "레이트"), ("adaptive", "250-8000 Hz"), ("fixed", "1000 Hz")]}[LANG]
RICH = {"en": ("Formatted on the server", "bold", "colour", "a table"),
        "ko": ("서버에서 서식을 넣은 글", "굵게", "색", "표")}[LANG]
# Sizes are set large enough to read in the GIF.
BIG = 'style="font-size:15pt"'
HTML = (f'<p {BIG}><b>{RICH[0]}</b>: <b>{RICH[1]}</b>, <span style="color:#c62828">{RICH[2]}</span>, '
        f'<i>{RICH[3]}</i></p>\n<table border="1" cellpadding="4" cellspacing="0">'
        + "".join("<tr>" + "".join(f'<th bgcolor="#d6e6f5" {BIG}>{c}</th>' if i == 0 else f"<td {BIG}>{c}</td>"
                                   for c in r) + "</tr>" for i, r in enumerate(ROWS))
        + "</table>\n<p></p>")
PLAIN = f"{RICH[0]}: {RICH[1]}, {RICH[2]}, {RICH[3]}\n" + "".join("\t".join(r) + "\n" for r in ROWS)
LATE_MS = int(os.environ.get("LATE_MS", "20"))
LATE_SECS = float(os.environ.get("LATE_SECS", "2.5"))
RISE_TO = int(os.environ.get("RISE_TO", "8000"))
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
    if t_rec is None:
        sys.exit("scene: " + why)
    mark("fail", why)
    stop()
    sys.exit("scene: " + why)


def window(title, key="title"):
    for w in json.loads(d("windows")):
        if w[key] == title:
            return w
    return None


def wait_window(title, present=True, timeout=15, key="title"):
    end = time.time() + timeout
    while time.time() < end:
        w = window(title, key)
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


def copy_on_server(what):
    """Has the fake server copy `what` (see fake_server.py) and waits until
    the relay has put it on the desktop clipboard."""
    n = len(lines())
    with open(COPY + ".new", "w", encoding="utf-8") as f:
        json.dump(what, f)
    os.rename(COPY + ".new", COPY)
    if not wait_log(r"clipboard: server -> desktop", n, 10):
        fail("no 'clipboard: server -> desktop' in the log")


def paste():
    d("keys", "0xffe3", "0x76")                  # Ctrl+V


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


for f in (LATE, COPY):
    try:
        os.unlink(f)
    except FileNotFoundError:
        pass
# The relay asked for the clipboard when it started; GNOME shows its
# Remote Desktop dialog until it is answered.
dlg = wait_window(DIALOG, key="wmclass")
d("move", *L["park"])
time.sleep(0.5)
t_rec = float(d("rec", f"{OUT}/take.mkv").split()[1])
time.sleep(1.5)
mark("start")
at(dlg, "dlg_input", 1.0)
time.sleep(0.3)
d("click")
time.sleep(0.8)                                  # the toggle turns on, Share wakes
at(dlg, "dlg_share", 0.6)
time.sleep(0.3)
d("click")
if not wait_log(r"clipboard: ready", 0, 10):
    fail("no 'clipboard: ready' in the log")
wait_window(DIALOG, present=False, key="wmclass")
d("move", *L["park"], 0.6)
time.sleep(1.0)
mark("allowed")
d("move", *L["tray"], 0.8)
d("click")
time.sleep(2.2)                                  # menu: Connected, the rate
mark("menu")
d("move", *L["menu_settings"], 0.5)
time.sleep(0.2)
d("click")
w = wait_window(SETTINGS)
time.sleep(0.3)
mark("settings_open", w["x"], w["y"], w["w"], w["h"])
# egui keeps showing a tooltip for a window the pointer never entered;
# crossing it clears that.
at(w, "inside", 0.5)
d("move", *L["park"], 0.6)
time.sleep(1.8)                                  # adaptive 250-8000 Hz, clipboard on
mark("settings")
time.sleep(3.0)                                  # the live log: the rate climbing
mark("rising")
# Quick answers: let it climb to the top before the client falls behind.
r = wait_rate(0, "up", RISE_TO, 60)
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
time.sleep(1.5)

# The clipboard: a text editor opens here, the server copies a line, and
# Ctrl+V pastes it.
mark("editor_start")
subprocess.Popen(["gnome-text-editor", "--standalone", "--new-window"],
                 stdout=open("/tmp/editor.log", "w"), stderr=subprocess.STDOUT)
e = wait_window(EDITOR, key="wmclass", timeout=30)
time.sleep(1.0)
e = window(EDITOR, key="wmclass")
mark("editor", e["x"], e["y"], e["w"], e["h"])
time.sleep(1.0)
copy_on_server({"text": COPIED})
at(e, "editor_text", 0.7)
time.sleep(0.2)
d("click")
time.sleep(0.5)
paste()
time.sleep(0.4)
d("move", *L["park"], 0.6)
time.sleep(2.5)
mark("pasted")

# Writer: formatted text keeps its bold, colour and table, and a picture
# pastes as a picture. Writer opens below the settings window's title bar,
# which the fixed mode scene clicks.
mark("writer_start")
subprocess.Popen(["libreoffice", "--writer", "--norestore", "--nologo"],
                 stdout=open("/tmp/writer.log", "w"), stderr=subprocess.STDOUT)
o = wait_window(WRITER, key="wmclass", timeout=90)
time.sleep(3.0)
o = window(WRITER, key="wmclass")
d("movewin", o["title"], *L["writer_at"])
time.sleep(1.0)
o = window(WRITER, key="wmclass")
mark("writer", o["x"], o["y"], o["w"], o["h"])
time.sleep(1.0)
copy_on_server({"html": HTML, "text": PLAIN})
at(o, "writer_text", 0.7)
time.sleep(0.2)
d("click")
time.sleep(0.5)
paste()
time.sleep(0.4)
d("move", *L["park"], 0.6)
time.sleep(2.5)
mark("html_pasted")
copy_on_server({"image": True})
time.sleep(0.5)
paste()
time.sleep(3.0)
mark("image_pasted")

# Fixed mode: one rate, always.
w = window(SETTINGS)
at(w, "title", 0.7)
time.sleep(0.15)
d("click")
time.sleep(0.6)                                  # the settings window comes up
mark("fixed_start")
at(w, "mode_combo", 0.6)
time.sleep(0.15)
d("click")
time.sleep(0.6)                                  # combo open
at(w, "mode_fixed", 0.35)
time.sleep(0.25)
d("click")
time.sleep(1.2)                                  # polling_rate in place of min/max
n = len(lines())
at(w, "save", 0.5)
time.sleep(0.25)
d("click")
if not wait_log(r"settings applied: mode adaptive -> fixed", n, 5):
    fail("no 'settings applied' in the log")
time.sleep(1.5)
mark("fixed")
at(w, "close", 0.8)
time.sleep(0.2)
d("click")
wait_window(SETTINGS, present=False)
d("move", *L["tray"], 0.8)
d("click")
time.sleep(2.0)                                  # menu: the fixed rate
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
