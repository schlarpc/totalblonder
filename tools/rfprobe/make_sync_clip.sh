#!/usr/bin/env bash
# Makes the sync test clip (sync.ts) and its subtitle file (sync.srt) in the current
# directory: a white frame and a 1 kHz beep every 30 frames (1.001 s) for two minutes, the
# second's number on the picture, and a caption "CUE n" from second n for 1.5 s at every
# fifth. See sync.py.
set -euo pipefail
ffmpeg -nostdin -v error -y \
  -f lavfi -i "color=black:s=1280x720:r=30000/1001,drawbox=enable='eq(mod(n,30),0)':color=white:t=fill,drawtext=text='%{eif\:n/30\:d}':fontcolor=gray:fontsize=120:x=80:y=80" \
  -f lavfi -i "aevalsrc='if(lt(mod(t,1.001),0.05),0.5*sin(2*PI*1000*t),0)|if(lt(mod(t,1.001),0.05),0.5*sin(2*PI*1000*t),0)':s=48000" \
  -t 120.12 -c:v libx264 -preset veryfast -b:v 3M -g 30 -bf 2 -pix_fmt yuv420p \
  -c:a ac3 -b:a 192k -metadata:s:a:0 language=eng -f mpegts sync.ts
python3 - <<'PY'
def t(x):
    ms = int(round(x * 1000))
    return "%02d:%02d:%02d,%03d" % (ms // 3600000, ms // 60000 % 60, ms // 1000 % 60, ms % 1000)
with open("sync.srt", "w") as o:
    for k, n in enumerate(range(5, 120, 5), 1):
        s = n * 1.001
        o.write("%d\n%s --> %s\nCUE %d\n\n" % (k, t(s), t(s + 1.5), n))
PY
