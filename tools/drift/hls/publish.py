#!/usr/bin/env python3
"""A live HLS origin whose clock runs PPM parts per million fast.
usage: publish.py PPM SECONDS [PORT=8780]
Reads seg/all.m3u8 (segments cut once from sync.ts, looped, continuous time stamps).
Segment i is published when the media up to its end has "happened" on the origin's clock:
at T0 + end_i / (1 + PPM/1e6) on ours (CLOCK_MONOTONIC). The playlist is a sliding window of
WINDOW segments, rewritten atomically (rename) right after the segment is linked in.
The first PRE segments are there at the start (an origin that has been running).
Each publish is logged to pub/publish.log: index, monotonic time since T0, media end time."""
import sys, os, time, threading, functools, http.server
ppm = float(sys.argv[1]); secs = float(sys.argv[2]); port = int(sys.argv[3]) if len(sys.argv) > 3 else 8780
here = os.path.dirname(os.path.abspath(__file__)); src = os.path.join(here, "seg"); pub = os.path.join(here, "pub")
WINDOW = 6; PRE = 5
segs = []; dur = None
for line in open(os.path.join(src, "all.m3u8")):
    line = line.strip()
    if line.startswith("#EXTINF:"): dur = float(line[8:].split(",")[0])
    elif line and not line.startswith("#"): segs.append((line, dur))
os.makedirs(pub, exist_ok=True)
for f in os.listdir(pub): os.unlink(os.path.join(pub, f))
class H(http.server.SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, fmt, *a):
        with open(os.path.join(here, "access.log"), "a") as f:
            f.write("%.3f %s\n" % (time.monotonic(), fmt % a))
    def end_headers(self):
        self.send_header("Cache-Control", "no-store"); super().end_headers()
srv = http.server.ThreadingHTTPServer((os.environ.get("BIND", "127.0.0.1"), port), functools.partial(H, directory=pub))
threading.Thread(target=srv.serve_forever, daemon=True).start()
def playlist(last):
    first = max(0, last - WINDOW + 1)
    out = ["#EXTM3U", "#EXT-X-VERSION:3", "#EXT-X-TARGETDURATION:3", "#EXT-X-MEDIA-SEQUENCE:%d" % first]
    for name, d in segs[first:last + 1]: out += ["#EXTINF:%.6f," % d, name]
    tmp = os.path.join(pub, ".live.tmp")
    with open(tmp, "w") as f: f.write("\n".join(out) + "\n")
    os.rename(tmp, os.path.join(pub, "live.m3u8"))
rate = 1 + ppm / 1e6
# env DRAIN="SECONDS PPM0": for the first SECONDS the clock runs PPM0 fast instead (to use up
# or build the server's lead quickly), then PPM as asked.
drain_s, drain_rate = 0.0, rate
if os.environ.get("DRAIN"):
    a = os.environ["DRAIN"].split(); drain_s = float(a[0]); drain_rate = 1 + float(a[1]) / 1e6
log = open(os.path.join(pub, "publish.log"), "w")
for i in range(PRE): os.link(os.path.join(src, segs[i][0]), os.path.join(pub, segs[i][0]))
playlist(PRE - 1)
base = sum(d for _, d in segs[:PRE]); end = base
t0 = time.monotonic()
for i in range(PRE, len(segs)):
    end += segs[i][1]
    m = end - base
    due = t0 + (m / drain_rate if m / drain_rate <= drain_s else drain_s + (m - drain_s * drain_rate) / rate)
    if due - t0 > secs: break
    while True:
        left = due - time.monotonic()
        if left <= 0: break
        time.sleep(left if left < 0.05 else left - 0.02)
    os.link(os.path.join(src, segs[i][0]), os.path.join(pub, segs[i][0]))
    playlist(i)
    log.write("%d %.6f %.6f\n" % (i, time.monotonic() - t0, end - base)); log.flush()
    old = i - WINDOW - 3
    if old >= 0: os.unlink(os.path.join(pub, segs[old][0]))
