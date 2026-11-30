#!/usr/bin/env bash
# loop.ts: the first 32.032 s of sync.ts (960 pictures, 1001 AC-3 frames: both streams end on
# the same instant, so the clip loops without a seam), streams copied.
cd "$(dirname "$0")"
ffmpeg -nostdin -v error -y -i sync.ts -map 0 -c copy -frames:v 960 -frames:a 1004 -pes_payload_size 0 -f mpegts loop_long.ts
python3 - <<'PY'
d=open('loop_long.ts','rb').read(); o=open('loop.ts','wb'); na=nv=0
for i in range(len(d)//188):
    p=d[i*188:i*188+188]; pid=((p[1]&0x1f)<<8)|p[2]
    if pid==257:
        if p[1]&0x40: na+=1
        if na>1001: continue
    if pid==256 and p[1]&0x40: nv+=1
    o.write(p)
print("pictures",nv,"audio PES kept",min(na,1001))
PY
rm loop_long.ts
