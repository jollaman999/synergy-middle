#!/usr/bin/env python3
"""Summarises a trace written by `synergy-middle --trace FILE`.

    python3 scripts/trace-summary.py TRACE.tsv [TRACE.tsv ...]

Tells apart where uneven cursor motion comes from:
  - moves arriving from the server in clumps: the gaps between reads and
    how many moves came in one read;
  - the relay's own clock: how late moves left after their tick, and the
    spacing of sent moves against the interval;
  - the desktop falling behind: how often adaptive samples saw a backlog,
    and moves held back because the client had not read the last one.

Standard library only.
"""

import math
import sys
from collections import Counter, defaultdict

# Gaps between reads at least this long are pauses, not motion.
PAUSE_US = 100_000

GAP_BUCKETS_MS = [0.25, 0.5, 1, 2, 4, 8, 16, 50, 100]
MOVE_BUCKETS = [(1, 1), (2, 2), (3, 3), (4, 4), (5, 8), (9, None)]
# Rate changes listed one by one; the rest are only counted.
RATE_LINES = 30


def pct(values, p):
    """Nearest-rank percentile of a sorted list."""
    if not values:
        return None
    k = math.ceil(p / 100 * len(values)) - 1
    return values[max(0, min(len(values) - 1, k))]


def ms(us):
    return "-" if us is None else f"{us / 1000:.2f}"


def share(n, total):
    return f"{100 * n / total:5.1f}%" if total else "    -"


class Conn:
    def __init__(self):
        self.reads = []  # (t_us, moves) for reads with moves
        self.other = Counter()
        self.sends = Counter()
        self.late = []  # late_us of tick sends
        self.late_over_half = 0
        self.tick_times = []  # (t_us, interval_us) of tick sends
        self.holds = 0
        self.hold_bytes = []


def parse(path):
    conns = defaultdict(Conn)
    adapt = {"samples": 0, "moving": 0, "busy": 0, "blind": 0, "max_backlog": 0}
    windows = Counter()
    rates = []
    dropped = 0
    stop = None
    first = last = None
    events = 0
    with open(path, encoding="utf-8") as f:
        for n, line in enumerate(f, 1):
            if line.startswith("#") or not line.strip():
                continue
            fields = line.rstrip("\n").split("\t")
            try:
                t = int(fields[0])
                kind = fields[1]
            except (ValueError, IndexError):
                sys.exit(f"{path}:{n}: not a trace line: {line.rstrip()}")
            events += 1
            first = t if first is None else min(first, t)
            last = t if last is None else max(last, t)
            if kind == "recv":
                moves = int(fields[4])
                if moves:
                    conns[fields[2]].reads.append((t, moves))
            elif kind == "send":
                c = conns[fields[2]]
                how, late, interval = fields[3], int(fields[4]), int(fields[5])
                c.sends[how] += 1
                if how == "tick":
                    c.late.append(late)
                    if late * 2 > interval:
                        c.late_over_half += 1
                    c.tick_times.append((t, interval))
            elif kind == "hold":
                c = conns[fields[2]]
                c.holds += 1
                c.hold_bytes.append(int(fields[3]))
            elif kind == "msg":
                conns[fields[2]].other[fields[3]] += 1
            elif kind == "sample":
                adapt["samples"] += 1
                if fields[2] == "-":
                    adapt["blind"] += 1
                elif fields[3] == "1":
                    adapt["moving"] += 1
                    b = int(fields[2])
                    if b > 0:
                        adapt["busy"] += 1
                        adapt["max_backlog"] = max(adapt["max_backlog"], b)
            elif kind == "window":
                windows[fields[2]] += 1
            elif kind == "rate":
                rates.append((t, int(fields[2]), int(fields[3]), fields[4]))
            elif kind == "dropped":
                dropped += int(fields[2])
            elif kind == "stop":
                stop = fields[2]
    return {
        "conns": conns,
        "adapt": adapt,
        "windows": windows,
        "rates": rates,
        "dropped": dropped,
        "stop": stop,
        "span_us": (last - first) if events else 0,
        "events": events,
    }


def gap_table(gaps):
    edges = GAP_BUCKETS_MS
    counts = [0] * (len(edges) + 1)
    for g in gaps:
        g_ms = g / 1000
        for i, e in enumerate(edges):
            if g_ms < e:
                counts[i] += 1
                break
        else:
            counts[-1] += 1
    rows = []
    low = 0
    for i, e in enumerate(edges):
        rows.append((f"{low:g}-{e:g} ms", counts[i]))
        low = e
    rows.append((f">= {edges[-1]:g} ms", counts[-1]))
    return rows


def report_conn(name, c):
    print(f"connection {name}")
    moves = sum(m for _, m in c.reads)
    print(f"  arrivals: {len(c.reads)} reads with moves, {moves} moves")
    gaps = [b[0] - a[0] for a, b in zip(c.reads, c.reads[1:])]
    moving = sorted(g for g in gaps if g < PAUSE_US)
    pauses = len(gaps) - len(moving)
    if gaps:
        print(
            f"  gap between reads while moving (ms): p50 {ms(pct(moving, 50))}"
            f"  p90 {ms(pct(moving, 90))}  p99 {ms(pct(moving, 99))}"
            f"  max {ms(moving[-1] if moving else None)}"
            f"  ({pauses} pauses of {PAUSE_US // 1000} ms or more left out)"
        )
        for label, n in gap_table(gaps):
            print(f"    {label:>14}  {n:7d}  {share(n, len(gaps))}")
    per_read = Counter(m for _, m in c.reads)
    if c.reads:
        print("  moves per read:")
        for lo, hi in MOVE_BUCKETS:
            n = sum(v for k, v in per_read.items() if k >= lo and (hi is None or k <= hi))
            label = str(lo) if lo == hi else (f"{lo}+" if hi is None else f"{lo}-{hi}")
            print(f"    {label:>5}  {n:7d}  {share(n, len(c.reads))}")

    total = sum(c.sends.values())
    print(
        f"  sends: {total} (tick {c.sends['tick']}, fresh {c.sends['fresh']},"
        f" flush {c.sends['flush']})"
    )
    late = sorted(c.late)
    if late:
        print(
            f"  late after the tick (us): p50 {pct(late, 50)}  p99 {pct(late, 99)}"
            f"  max {late[-1]}; later than half an interval: {c.late_over_half}"
            f" ({share(c.late_over_half, len(late)).strip()})"
        )
    spacing = sorted(
        abs((b[0] - a[0]) - b[1])
        for a, b in zip(c.tick_times, c.tick_times[1:])
        if b[0] - a[0] < 2 * b[1]
    )
    if spacing:
        print(
            f"  spacing of back-to-back tick sends off the interval (us):"
            f" p50 {pct(spacing, 50)}  p99 {pct(spacing, 99)}  max {spacing[-1]}"
        )
    if c.holds:
        hb = sorted(c.hold_bytes)
        print(
            f"  held for an unread client: {c.holds} ticks,"
            f" unread bytes p50 {pct(hb, 50)} max {hb[-1]}"
        )
    else:
        print("  held for an unread client: 0 ticks")
    if c.other:
        codes = ", ".join(f"{k} {v}" for k, v in c.other.most_common())
        print(f"  other messages: {codes}")


def main(argv):
    if len(argv) < 2 or argv[1] in ("-h", "--help"):
        print(__doc__.strip())
        return 0 if len(argv) == 2 else 2
    for i, path in enumerate(argv[1:]):
        if i:
            print()
        summarise(path)
    return 0


def summarise(path):
    s = parse(path)
    print(
        f"{path}: {s['events']} events over {s['span_us'] / 1e6:.1f} s,"
        f" dropped {s['dropped']}, ended: {s['stop'] or 'no stop line (killed?)'}"
    )
    for name in sorted(s["conns"], key=int):
        report_conn(name, s["conns"][name])
    a = s["adapt"]
    if a["samples"]:
        readable = a["samples"] - a["blind"]
        print("adaptive")
        print(
            f"  samples: {a['samples']}, unreadable {a['blind']};"
            f" readable while moving {a['moving']}, of them with a backlog {a['busy']}"
            f" ({share(a['busy'], a['moving']).strip()}), largest {a['max_backlog']} bytes"
        )
        if readable == 0:
            print("  no readable sample: the desktop's queue was not found")
        if s["windows"]:
            w = ", ".join(f"{k} {v}" for k, v in s["windows"].most_common())
            print(f"  windows: {w}")
    if s["rates"]:
        rates = s["rates"]
        hz = [r[2] for r in rates]
        print(f"rate changes: {len(rates)}, set between {min(hz)} and {max(hz)} Hz")
        for t, a_hz, b_hz, why in rates[:RATE_LINES]:
            print(f"  {t / 1e6:9.3f} s  {a_hz} -> {b_hz} Hz  ({why})")
        if len(rates) > RATE_LINES:
            t, _, b_hz, _ = rates[-1]
            print(f"  ... {len(rates) - RATE_LINES} more, the last at {t / 1e6:.3f} s to {b_hz} Hz")


if __name__ == "__main__":
    sys.exit(main(sys.argv))
