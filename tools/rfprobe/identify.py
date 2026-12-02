#!/usr/bin/env python3
"""Which clip of tools/rfprobe/unique.sh a captured program carries, from its picture and from
its sound, and the picture's size.

usage: identify.py FILE.ts   ->  "video I audio J WxH" (I, J: the index read, or -1)

The picture: one frame four seconds in, its top band cut into eight bars between the first
white pixel (the white reference bar; a narrower picture has black beside it) and the mirror
of that position: white reference, six bits (most significant first), black reference. The
sound: the tone of a quarter second, 300 + 50 * index Hz, if it stands out five times over the
other sixty-three."""
import subprocess, sys, struct, cmath, math

f = sys.argv[1]
def run(*a):
    return subprocess.run(a, capture_output=True).stdout
size = run("ffprobe", "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=width,height",
           "-of", "csv=p=0:s=x", f).decode().split("\n")[0].strip().rstrip("x")
W, H = 704, 480
g = run("ffmpeg", "-nostdin", "-v", "quiet", "-ss", "4", "-i", f, "-frames:v", "1", "-vf", f"scale={W}:{H}",
        "-pix_fmt", "gray", "-f", "rawvideo", "-")
vid = -1
if len(g) == W * H:
    row = [sum(g[y * W + x] for y in range(20, 60)) / 40 for x in range(W)]
    x0 = next((x for x in range(W // 3) if row[x] > 160), None)
    if x0 is not None:
        bar = (W - 2 * x0) / 8
        v = [sum(row[int(x0 + (k + 0.3) * bar):int(x0 + (k + 0.7) * bar)]) / max(1, int(0.4 * bar)) for k in range(8)]
        if v[0] > 160 and v[7] < 90 and all(b > 160 or b < 90 for b in v):
            vid = sum((1 << (5 - k)) for k in range(6) if v[1 + k] > 160)
a = run("ffmpeg", "-nostdin", "-v", "quiet", "-ss", "3", "-i", f, "-t", "2", "-ac", "1", "-ar", "8000",
        "-f", "s16le", "-")
aud = -1
n = len(a) // 2
if n >= 8000:
    s = struct.unpack(f"<{n}h", a[:2 * n])[:2000]
    mags = []
    for i in range(64):                       # a quarter second: the server may move the pitch
                                              # by a hertz or two when it follows an input's clock
        w = cmath.exp(-2j * math.pi * (300 + 50 * i) / 8000)
        acc, ph = 0j, 1 + 0j
        for x in s:
            acc += x * ph; ph *= w
        mags.append((abs(acc), i))
    mags.sort(reverse=True)
    # a tone, at whatever level the program's loudness left it: five times the next candidate
    if mags[0][0] > 2000 * 20 and mags[0][0] > 5 * mags[1][0]:
        aud = mags[0][1]
print(f"video {vid} audio {aud} {size}")
