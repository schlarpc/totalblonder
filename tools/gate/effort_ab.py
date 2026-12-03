#!/usr/bin/env python3
"""The deadline policy under a load just past what fits: builds (or options) against each other.

    python3 -I tools/gate/effort_ab.py --device cuda|hip --lineup hd|sd|mix --sessions N
        [--budget 0.85] [--seconds 20] [--warmup 100] [--rounds 5] [--lock FILE] [--disturbed 3.0]
        [--quality DIR [--write 2]] [--json FILE] LABEL=tb-m2venc[,extra,args] ...
    python3 -I tools/gate/effort_ab.py ... --scan N,N,N... LABEL=tb-m2venc[,extra,args]

Each run is paced with the deadline policy on (`--paced --deadline --budget B`): a tick is due
B of a period after its start. Printed per run and, per build, the median, least and greatest
over the rounds: pictures given up (frozen frames), ticks coded at reduced effort (without
the second motion pass), ticks that ended after their deadline, the median tick, and the cost of the pass as the policy had learned it by the end of the run (in units
of a macroblock's other work); the counts are of the
timed ticks, which are those after the first --warmup (the policy's warm-up and the card's)
and before the last sixteen (the sessions end in them: every session of a mix codes its last
pictures in the same ticks, which then give some up whatever the load was). The builds take
turns, in the opposite order every other round.

Line-ups (clips of M2V_MEDIA, crowd_run, input on the card, staggered). None is anybody's real
line-up: a change is a gain when it is one on all of them.
  hd    N x 1080i
  sd    N x 480i
  mix   N/4 x 1080i + N/2 x 720p59.94 + N/4 x 480i (N a multiple of 4), ticks of 59.94 Hz

--scan: one run of the first build at each count, to find the count at which it gives up a
steady trickle of pictures (what the comparison is to be made at).

--quality DIR: the first --write streams of each group are written to DIR, decoded by ffmpeg
and compared with their source, picture by picture: PSNR-Y and SSIM-Y over the pictures of
the timed ticks (a picture given up is in the stream as the picture before, as a viewer sees
it) and the bit rate of the whole stream. The comparison runs after the timed run, not
beside it.

--disturbed X: a run with a tick (after the first sixteen) longer than X times the time a
tick has to its deadline (B of a period) is taken as stalled by another user of the card,
discarded and run again (at most eleven times; 0: every run counts, as it must beside a
server that is always there). A stall before the timed ticks counts too: the driver is then
behind for hundreds of ticks. Shorter stalls stay in: they fall on every build alike.
--lock FILE: every run inside `flock FILE` (several users of one card take turns).
"""
import argparse
import concurrent.futures as cf
import json
import os
import re
import statistics as st
import subprocess
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import formats as F  # noqa: E402


# The last ticks of a run, not counted: the sessions end in them.
TAIL = 16


def groups(lineup, n, seconds):
    """[(format, sessions, frames)] of a line-up of n sessions."""
    f30, f60 = int(seconds * 30), int(seconds * 60)
    if lineup == "hd":
        return [("1080i", n, f30)]
    if lineup == "sd":
        return [("480i", n, f30)]
    if n % 4:
        sys.exit("mix: the sessions are a multiple of 4")
    return [("1080i", n // 4, f30), ("720p", n // 2, f60), ("480i", n // 4, f30)]


def command(binary, device, grs, budget, extra, out, write, warmup):
    a = [binary, "--device", device]
    for i, (fmt, n, frames) in enumerate(grs):
        a += (["--group"] if i else []) + F.enc_args(fmt, "crowd_run")[1:]
        a += ["--sessions", str(n), "--stagger", "--frames", str(frames)]
    a += ["--input-mode", "dev", "--warmup", str(warmup), "--paced", "--deadline", "--budget", str(budget)]
    a += ["--json", out + ".json", "--ticklog", out + ".ticks"]
    if write:
        a += ["--output", out, "--write", str(write)]
    return a + extra


def stream_name(out, grs, gi, s):
    """`tb-m2venc`'s name of the stream of session s of group gi (run.rs: out_name)."""
    return out + (".g%d" % gi if len(grs) > 1 else "") + (".%d" % s if grs[gi][1] > 1 else "") + ".m2v"


def compare(m2v, fmt, s, frames, skip, tail):
    """PSNR-Y, SSIM-Y and Mbit/s of a coded stream against its source, without the first
    `skip` pictures and the last `tail`: session s of a group is given frame (n + 7 s) mod the clip's frames as
    its frame n (run.rs). Both inputs are given the format's frame rate: the filters pair
    pictures by time."""
    w, h = F.FORMATS[fmt]["size"]
    fb = w * h * 3 // 2
    clip = F.clip_path("crowd_run", fmt)
    nclip = os.path.getsize(clip) // fb
    rate = "%d/%d" % F.FORMATS[fmt]["fps"]
    cut = "trim=start_frame=%d:end_frame=%d,setpts=PTS-STARTPTS," % (skip, frames - tail)
    p = subprocess.Popen(
        ["ffmpeg", "-hide_banner", "-nostats", "-v", "info", "-r", rate, "-f", "mpegvideo", "-i", m2v,
         "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", "%dx%d" % (w, h), "-framerate", rate, "-i", "pipe:0",
         "-filter_complex", "[0:v]" + cut + "split[a][b];[1:v]" + cut + "split[c][d];"
         "[a][c]psnr=shortest=1[o1];[b][d]ssim=shortest=1[o2]",
         "-map", "[o1]", "-f", "null", "-", "-map", "[o2]", "-f", "null", "-"],
        stdin=subprocess.PIPE, stderr=subprocess.PIPE, stdout=subprocess.DEVNULL)

    def feed():
        try:
            with open(clip, "rb") as f:
                for n in range(frames):
                    f.seek(((n + 7 * s) % nclip) * fb)
                    p.stdin.write(f.read(fb))
            p.stdin.close()
        except BrokenPipeError:
            pass

    with cf.ThreadPoolExecutor(1) as ex:
        fut = ex.submit(feed)
        err = p.stderr.read().decode(errors="replace")
        fut.result()
    p.wait()
    m = re.search(r"PSNR y:([\d.inf]+)", err)
    q = re.search(r"SSIM Y:([\d.]+)", err)
    n = re.findall(r"frame=\s*(\d+)", err)
    if not m or not q:
        sys.exit("compare failed: %s\n%s" % (m2v, err[-600:]))
    if n and int(n[-1]) != frames - skip - tail:
        sys.exit("%s: %s pictures compared, %d coded less %d and %d" % (m2v, n[-1], frames, skip, tail))
    fps = F.fps(fmt)
    return dict(psnr=float(m.group(1)), ssim=float(q.group(1)), mbps=os.path.getsize(m2v) * 8 * fps / frames / 1e6)


def run(binary, device, grs, budget, extra, lock, qdir, write, warmup, disturbed, cols, dropped=None):
    """A run that was not disturbed (or the sixth try)."""
    for attempt in range(12):
        r = run_once(binary, device, grs, budget, extra, lock, qdir, write, warmup, disturbed)
        if not r["disturbed"] or attempt == 11:
            return r
        if dropped is not None:
            dropped[0] += 1
        print(line("  (disturbed)", r, COLS), flush=True)


def run_once(binary, device, grs, budget, extra, lock, qdir, write, warmup, disturbed):
    """One run: its counts, and with --quality the mean over its written streams."""
    with tempfile.TemporaryDirectory(dir=qdir) as td:
        out = os.path.join(td, "o")
        cmd = command(binary, device, grs, budget, extra, out, write if qdir else 0, warmup)
        if lock:
            cmd = ["flock", lock] + cmd
        r = subprocess.run(cmd, capture_output=True, text=True)
        if r.returncode != 0:
            sys.exit("run failed: %s\n%s%s" % (" ".join(cmd), r.stdout[-2000:], r.stderr[-2000:]))
        j = json.load(open(out + ".json"))
        # the tick log (run.rs): tick, ms, ..., [14] pictures given up, [17] candidates,
        # [18] late, [19] at reduced effort (a build without the effort step has no such column)
        every = [l.split() for l in open(out + ".ticks")]
        rows = every[warmup:len(every) - TAIL]
        longest = max(float(f[1]) for f in every[16:])
        res = dict(disturbed=bool(disturbed) and longest > disturbed * budget * j["period_ms"], longest=longest,
                   pictures=sum(int(f[17]) for f in rows), given_up=sum(int(f[14]) for f in rows),
                   reduced_ticks=sum(int(f[19]) for f in rows if len(f) > 19), ticks=len(rows),
                   late=sum(int(f[18]) for f in rows), p50=j["tick_p50_ms"], max=longest,
                   reduced_all=j.get("reduced", 0), given_up_all=j["shed"], pass_cost=j.get("pass_cost", 0.0))
        if qdir and not res["disturbed"]:
            # the pictures of the warm-up ticks and of the last ticks (three more of each for
            # the reordering)
            top = max(F.fps(fmt) for fmt, _, _ in grs)
            jobs = [(stream_name(out, grs, gi, s), fmt, s, frames, int(warmup * F.fps(fmt) / top) + 3,
                     int(TAIL * F.fps(fmt) / top) + 3)
                    for gi, (fmt, n, frames) in enumerate(grs) for s in range(min(write, n))]
            with cf.ThreadPoolExecutor(4) as ex:
                q = list(ex.map(lambda a: compare(*a), jobs))
            for k in ("psnr", "ssim", "mbps"):
                res[k] = st.mean(x[k] for x in q)
            res["least_psnr"] = min(x["psnr"] for x in q)
        elif qdir:
            res.update(psnr=0.0, ssim=0.0, mbps=0.0, least_psnr=0.0)
    return res


COLS = [("given_up", "given up", "%d"), ("reduced_ticks", "red. ticks", "%d"), ("late", "late", "%d"),
        ("ticks", "ticks", "%d"), ("pictures", "pictures", "%d"), ("p50", "p50 ms", "%.2f"), ("max", "max ms", "%.1f"),
        ("pass_cost", "pass cost", "%.4f")]
QCOLS = [("psnr", "PSNR-Y", "%.3f"), ("least_psnr", "least", "%.3f"), ("ssim", "SSIM-Y", "%.4f"), ("mbps", "Mbit/s", "%.3f")]


def line(label, r, cols):
    return "%-14s" % label + " ".join("%10s" % (f % r[k]) for k, _, f in cols)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--device", required=True, choices=["cuda", "hip"])
    ap.add_argument("--lineup", required=True, choices=["hd", "sd", "mix"])
    ap.add_argument("--sessions", type=int)
    ap.add_argument("--scan")
    ap.add_argument("--budget", type=float, default=0.85)
    ap.add_argument("--seconds", type=float, default=20)
    ap.add_argument("--warmup", type=int, default=100)
    ap.add_argument("--rounds", type=int, default=5)
    ap.add_argument("--lock")
    ap.add_argument("--disturbed", type=float, default=3.0)
    ap.add_argument("--quality")
    ap.add_argument("--write", type=int, default=2)
    ap.add_argument("--json")
    ap.add_argument("builds", nargs="+")
    o = ap.parse_args()
    builds = []
    for b in o.builds:
        label, rest = b.split("=", 1)
        binary, *extra = rest.split(",")
        builds.append((label, binary, extra))
    if o.quality:
        os.makedirs(o.quality, exist_ok=True)
    cols = COLS + (QCOLS if o.quality else [])
    head = "%-14s" % "" + " ".join("%10s" % h for _, h, _ in cols)

    if o.scan:
        label, binary, extra = builds[0]
        print("%s, %s, budget %.2f, %g s: one run a count\n%s" % (label, o.lineup, o.budget, o.seconds, head))
        for n in (int(x) for x in o.scan.split(",")):
            r = run(binary, o.device, groups(o.lineup, n, o.seconds), o.budget, extra, o.lock, o.quality, o.write,
                    o.warmup, o.disturbed, cols)
            print(line("%d sessions" % n, r, cols), flush=True)
        return

    if not o.sessions:
        sys.exit("--sessions N or --scan N,N,...")
    grs = groups(o.lineup, o.sessions, o.seconds)
    print("%s: %s, budget %.2f, %g s a run, %d rounds" % (
        o.lineup, " + ".join("%d x %s" % (n, f) for f, n, _ in grs), o.budget, o.seconds, o.rounds))
    print(head, flush=True)
    runs = {b[0]: [] for b in builds}
    dropped = {b[0]: [0] for b in builds}
    for rnd in range(o.rounds):
        for label, binary, extra in builds if rnd % 2 == 0 else builds[::-1]:
            r = run(binary, o.device, grs, o.budget, extra, o.lock, o.quality, o.write, o.warmup,
                    o.disturbed, cols, dropped[label])
            runs[label].append(r)
            print(line(label, r, cols), flush=True)
    print()
    for label, rs in runs.items():
        for name, f in (("median", st.median), ("least", min), ("greatest", max)):
            print(line("%s %s" % (label, name), {k: f(r[k] for r in rs) for k, _, _ in cols}, cols))
        print("%s: %d runs, %d more discarded as disturbed" % (label, len(rs), dropped[label][0]))
    if o.json:
        json.dump(dict(lineup=o.lineup, sessions=o.sessions, budget=o.budget, seconds=o.seconds, runs=runs,
                       discarded={k: v[0] for k, v in dropped.items()}), open(o.json, "w"), indent=1)


main()
