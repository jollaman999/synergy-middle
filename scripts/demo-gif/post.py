# Cuts the long waits out of take.mkv using marks.txt, puts one caption per
# scene at the bottom and writes the GIF, plus a few frames to check.
# usage: post.py OUTDIR GIF [FRAMESDIR]
import os, subprocess, sys

# A kept range closer than this to the one before is joined to it.
MERGE = 2.0
WIDTH = int(os.environ.get("GIF_WIDTH", "800"))
FPS = int(os.environ.get("GIF_FPS", "12"))
COLORS = int(os.environ.get("GIF_COLORS", "80"))
STATS = os.environ.get("GIF_STATS", "full")
DITHER = os.environ.get("GIF_DITHER", "none")
# The tray dot's colours (LIME, AMBER, GRAY, RED in src/tray/icon.rs). The
# dot is a few pixels, too few to earn a place among the palette's colours,
# so without these lime came out beige. Boxes of them go into what the
# palette is made from, not into the GIF.
DOT_COLORS = ["8fd14f", "d29922", "8c959f", "cf222e"]


def read_marks(path):
    marks, vals = {}, {}
    for line in open(path):
        name, t, *rest = line.split()
        marks[name] = float(t)
        vals[name] = rest
    return marks, vals


def cut(raw):
    """Joins ranges less than MERGE apart; returns the ranges and the seconds skipped before each raw range."""
    segments, gaps = [], []
    for a, b in raw:
        if segments and a - segments[-1][1] < MERGE:
            gaps.append(0)
            segments[-1] = (segments[-1][0], b)
        else:
            gaps.append(round(a - segments[-1][1]) if segments else 0)
            segments.append((a, b))
    return segments, gaps


def edited(t, segments):
    """Source time -> time in the cut video; a time cut out maps to the cut."""
    base = 0.0
    for a, b in segments:
        if t <= b:
            return base + max(t - a, 0.0)
        base += b - a
    return base


# Caption texts by DEMO_LANG; "{later}" becomes "(N s later) " where a wait
# was cut out just before.
TEXTS = {
    "en": {
        "font": "Ubuntu Sans",
        "later": "({} s later) ",
        "ask": "First start: GNOME asks once to share the clipboard",
        "tray": "synergy-middle runs in the tray, in adaptive mode by default",
        "settings": "Settings...: adaptive 250-8000 Hz, clipboard shared, live log",
        "timing": "No display server socket here, so it times the client's answers",
        "climb": "{later}The client answers quickly, so the rate climbs",
        "late": "Now the client answers late for a moment (busy, simulated)...",
        "down": "{later}...so the rate steps down, to any Hz in between",
        "calm": "The client keeps up again...",
        "back": "{later}...so the rate climbs back, towards 8000 Hz",
        "paste": "Copied on the server PC, pasted here",
        "html": "Formatted text keeps its bold, colour and table",
        "image": "Images too: copied on the server PC, pasted as a picture",
        "fixed": "Or pick fixed: one rate, always",
        "info": "Info...: the version and the relay's live state",
    },
    "ko": {
        "font": "Noto Sans CJK KR",
        "later": "({}초 뒤) ",
        "ask": "처음 시작하면 GNOME 이 클립보드 공유를 한 번 묻습니다",
        "tray": "synergy-middle 은 트레이에서 실행됩니다. 기본은 adaptive 모드",
        "settings": "설정...: adaptive 250-8000 Hz, 클립보드 공유, 실시간 로그",
        "timing": "여기엔 디스플레이 서버 소켓이 없어 클라이언트 응답 시간을 잽니다",
        "climb": "{later}클라이언트가 빨리 응답하니 레이트가 오릅니다",
        "late": "이번엔 클라이언트가 잠깐 늦게 응답합니다(바쁜 상황 흉내)...",
        "down": "{later}...그래서 레이트가 내려갑니다(사이의 어떤 Hz 로든)",
        "calm": "클라이언트가 다시 따라옵니다...",
        "back": "{later}...그래서 레이트가 다시 8000 Hz 쪽으로 오릅니다",
        "paste": "서버 PC 에서 복사, 여기에 붙여넣기",
        "html": "서식 있는 글도 굵게, 색, 표가 그대로 붙습니다",
        "image": "이미지도 서버 PC 에서 복사해 그림으로 붙여넣기",
        "fixed": "고정 모드도 고를 수 있습니다: 늘 같은 레이트",
        "info": "정보...: 버전과 중계기의 실시간 상태",
    },
}
T = TEXTS[os.environ.get("DEMO_LANG", "en")]


def plan(m):
    raw = [  # source time ranges kept, in order
        (m["start"] - 1.2, m["rising"]),
        (m["risen"] - 2.0, m["late_shown"]),
        (m["down"] - 1.0, m["calm_shown"]),
        (m["up"] - 1.0, m["editor_start"]),
        (m["editor"] - 0.3, m["writer_start"]),
        (m["writer"] - 0.3, m["end"] + 0.3),
    ]
    segments, gaps = cut(raw)
    later = [T["later"].format(g) if g else "" for g in gaps]
    captions = [  # (source start, source end, text)
        (raw[0][0], m["allowed"], T["ask"]),
        (m["allowed"], m["menu"], T["tray"]),
        (m["menu"], m["settings"], T["settings"]),
        (m["settings"], raw[1][0], T["timing"]),
        (raw[1][0], m["late_on"], T["climb"].format(later=later[1])),
        (m["late_on"], raw[2][0], T["late"]),
        (raw[2][0], m["late_off"], T["down"].format(later=later[2])),
        (m["late_off"], raw[3][0], T["calm"]),
        (raw[3][0], m["up"] + 1.5, T["back"].format(later=later[3])),
        (m["up"] + 1.5, m["pasted"], T["paste"]),
        (raw[5][0], m["html_pasted"], T["html"]),
        (m["html_pasted"], m["image_pasted"], T["image"]),
        (m["image_pasted"], m["info_menu"], T["fixed"]),
        (m["info_menu"], raw[5][1], T["info"]),
    ]
    return segments, captions


def ts(t):
    cs = int(round(t * 100))
    return f"{cs // 360000}:{cs // 6000 % 60:02d}:{cs // 100 % 60:02d}.{cs % 100:02d}"


def size(video):
    r = subprocess.run(
        ["ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height",
         "-of", "csv=p=0", video],
        capture_output=True, text=True, check=True,
    )
    w, h = (int(v) for v in r.stdout.strip().split(","))
    return WIDTH, round(h * WIDTH / w / 2) * 2


def main(out, gif, frames):
    m, vals = read_marks(os.path.join(out, "marks.txt"))
    if "fail" in m:
        sys.exit("scene failed: " + " ".join(vals["fail"]))
    segments, captions = plan(m)
    take = os.path.join(out, "take.mkv")
    w, h = size(take)

    ass = os.path.join(out, "captions.ass")
    fs = round(19 * w / 800)
    with open(ass, "w") as f:
        f.write(
            f"[Script Info]\nScriptType: v4.00+\nPlayResX: {w}\nPlayResY: {h}\nWrapStyle: 0\n\n"
            "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, "
            "BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, "
            "Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n"
            # dark text on a light box, so the caption reads in a light themed GIF
            f"Style: Cap,{T['font']},{fs},&H00302C2C,&H00302C2C,&H18F2F2F2,&H00000000,0,0,0,0,100,100,0,0,3,"
            "7,0,2,20,20,14,1\n\n"
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
        )
        for a, b, text in captions:
            f.write(f"Dialogue: 0,{ts(edited(a, segments))},{ts(edited(b, segments))},Cap,,0,0,0,,{text}\n")

    parts = "".join(
        f"[0:v]trim=start={a:.2f}:end={b:.2f},setpts=PTS-STARTPTS[s{i}];" for i, (a, b) in enumerate(segments)
    )
    graph = (
        parts
        + "".join(f"[s{i}]" for i in range(len(segments)))
        + f"concat=n={len(segments)}:v=1[c];"
        + f"[c]fps={FPS},scale={w}:{h}:flags=lanczos,ass={ass},split[x][y];"
        + "[x]format=rgb24,"
        + ",".join(f"drawbox=x={20 + 60 * i}:y=20:w=40:h=40:color=0x{c}:t=fill" for i, c in enumerate(DOT_COLORS))
        + f",palettegen=max_colors={COLORS}:stats_mode={STATS}[p];"
        + f"[y][p]paletteuse=dither={DITHER}:diff_mode=rectangle"
    )
    subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-i", take, "-filter_complex", graph, gif], check=True)
    total = sum(b - a for a, b in segments)
    print(f"segments {[(round(a, 2), round(b, 2)) for a, b in segments]} total {total:.1f}s size {w}x{h}")
    for a, b, text in captions:
        print(f"{edited(a, segments):6.2f}-{edited(b, segments):6.2f}  {text}")

    os.makedirs(frames, exist_ok=True)
    length = edited(segments[-1][1], segments)
    for i, (a, b, _) in enumerate(captions, 1):
        ea, eb = edited(a, segments), edited(b, segments)
        for tag, t in (("mid", (ea + eb) / 2), ("end", eb - 0.3)):
            subprocess.run(
                ["ffmpeg", "-loglevel", "error", "-y", "-i", gif, "-ss", f"{min(max(t, 0), length - 0.6):.2f}",
                 "-frames:v", "1", os.path.join(frames, f"cap{i:02d}-{tag}.png")],
                check=True,
            )
    print(f"frames in {frames}, gif {gif} {os.path.getsize(gif) // 1024} KB")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else os.path.join(sys.argv[1], "frames"))
