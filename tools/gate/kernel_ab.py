#!/usr/bin/env python3
"""Builds of the encoder against each other, kernel by kernel: interleaved rounds of free runs.

    python3 -I tools/gate/kernel_ab.py --device cuda|hip [--lineup all|NAME,NAME...] [--rounds 10]
        [--lock FILE] LABEL=tb-m2venc[,extra,args] LABEL=tb-m2venc[,extra,args] ...

Per round and build two runs: a plain free run for the tick (its median), and a run with
`--profile-kernels` (every launch timed by itself on the device) for the microseconds of each
kernel per tick (the median tick of the run). The builds take turns, in the opposite order
every other round. Printed per build: median, mean, least, greatest and standard deviation
over the rounds.

Line-ups (clips of M2V_MEDIA, crowd_run). None is anybody's real line-up: a change is a gain
when it is one on all of them.
  1080i, 720p, 480i   one session, 3000 pictures (the clip repeats), the first 500 ticks not timed
  hd64    64 x 1080i, staggered, input on the card, the first 100 ticks not timed
  sd64    64 x 480i, the same
  mix64   16 x 1080i + 32 x 720p59.94 + 16 x 480i, the same, 720 ticks of 59.94 Hz

--lock FILE: every run inside `flock FILE` (several users of one card take turns).
Coded streams are not compared here: `crates/tb-golden/vectors/generate.sh --device D --check DIR`.
"""
import argparse
import json
import os
import re
import statistics as st
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import formats as F  # noqa: E402


def group(fmt):
    """The group options of one format on crowd_run (formats.enc_args without the binary)."""
    return F.enc_args(fmt, "crowd_run")[1:]


LINEUPS = ["1080i", "720p", "480i", "hd64", "sd64", "mix64"]


def lineup_args(name):
    if name in ("1080i", "720p", "480i"):
        return group(name) + ["--frames", "3000", "--warmup", "500"]
    if name == "hd64":
        a = group("1080i") + ["--sessions", "64", "--stagger", "--frames", "360"]
    elif name == "sd64":
        a = group("480i") + ["--sessions", "64", "--stagger", "--frames", "360"]
    else:
        a = group("1080i") + ["--sessions", "16", "--stagger", "--frames", "360"]
        a += ["--group"] + group("720p") + ["--sessions", "32", "--stagger", "--frames", "720"]
        a += ["--group"] + group("480i") + ["--sessions", "16", "--stagger", "--frames", "360"]
    return a + ["--input-mode", "dev", "--warmup", "100"]


def run(binary, device, lineup, extra, lock):
    cmd = [binary, "--device", device] + lineup_args(lineup) + extra
    if lock:
        cmd = ["flock", lock] + cmd
    r = subprocess.run(cmd, capture_output=True, text=True)
    if r.returncode != 0:
        sys.exit("run failed: %s\n%s%s" % (" ".join(cmd), r.stdout[-2000:], r.stderr[-2000:]))
    return r.stdout


def row(v):
    sd = st.stdev(v) if len(v) > 1 else 0.0
    return "%10.3f %10.3f %10.3f %10.3f %9.3f" % (st.median(v), st.mean(v), min(v), max(v), sd)


def bench(device, lineup, rounds, builds, lock, out):
    tick = {b[0]: [] for b in builds}
    kern = {b[0]: {} for b in builds}
    for rnd in range(rounds):
        for label, binary, extra in builds if rnd % 2 == 0 else builds[::-1]:
            m = re.search(r"tick ms: mean [\d.]+ p50 ([\d.]+)", run(binary, device, lineup, extra, lock))
            tick[label].append(float(m.group(1)))
            on = False
            for line in run(binary, device, lineup, extra + ["--profile-kernels"], lock).splitlines():
                f = line.split()
                if line.startswith("device time per kernel"):
                    on = True
                elif on and len(f) == 4 and f[0].startswith("k_"):
                    kern[label].setdefault(f[0], []).append(float(f[1]))
                else:
                    on = False
        print("round %d: %s" % (rnd, {k: v[-1] for k, v in tick.items()}), file=sys.stderr, flush=True)
    print("line-up %s on %s, %d rounds" % (lineup, device, rounds))
    print("%-30s %10s %10s %10s %10s %9s" % ("", "median", "mean", "least", "greatest", "sd"))
    for label, _, _ in builds:
        print("%-30s %s" % ("median tick, ms  " + label, row(tick[label])))
    names = []
    for label, _, _ in builds:
        names += [k for k in kern[label] if k not in names]
    print("per kernel, us per tick:")
    for k in names:
        for label, _, _ in builds:
            if k in kern[label]:
                print("%-30s %s" % (k + "  " + label, row(kern[label][k])))
    for label, _, _ in builds:
        n = min(len(v) for v in kern[label].values())
        print("%-30s %s" % ("all kernels  " + label, row([sum(v[i] for v in kern[label].values()) for i in range(n)])))
    if out:
        with open(out % lineup, "w") as f:
            json.dump({"device": device, "lineup": lineup, "tick_ms": tick, "kernel_us": kern}, f)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--device", required=True, choices=["cuda", "hip"])
    ap.add_argument("--lineup", default="all", help="all, or names of line-ups with commas")
    ap.add_argument("--rounds", type=int, default=10)
    ap.add_argument("--lock", help="run every encoder inside flock FILE")
    ap.add_argument("--json", help="write the samples to this file (%%s: the line-up)")
    ap.add_argument("builds", nargs="+", metavar="LABEL=BINARY[,ARG...]")
    a = ap.parse_args()
    builds = []
    for b in a.builds:
        label, _, rest = b.partition("=")
        parts = rest.split(",")
        if not parts[0]:
            ap.error("a build is LABEL=BINARY[,ARG...]: %r" % b)
        builds.append((label, parts[0], parts[1:]))
    names = LINEUPS if a.lineup == "all" else a.lineup.split(",")
    for lineup in names:
        if lineup not in LINEUPS:
            sys.exit("no such line-up: %s (of %s)" % (lineup, ", ".join(LINEUPS)))
    for lineup in names:
        bench(a.device, lineup, a.rounds, builds, a.lock, a.json)


if __name__ == "__main__":
    main()
