#!/usr/bin/env python3
"""Audio-to-video and caption-to-video offsets of the sync test clip, as captured.

usage: sync.py FILE.ts

The clip has a white frame, a 1 kHz beep and (every fifth second) a caption "CUE n" at the
same instants. Make it and its subtitle file with make_sync_clip.sh, give it to a program as
a file input with `subtitles`, capture the program from a tuner and run this on the capture.
Needs ffprobe.
"""
import sys,subprocess,re
f=sys.argv[1]
def run(a): return subprocess.run(a,capture_output=True,text=True).stdout
def shown(f):
    """Presentation times (s) of the pictures that carry a caption's end-of-caption command
    (CEA-608 field 1, 0x14 0x2F: the caption appears with that picture), read from the video's
    own caption data. (ffmpeg's caption reader finds nothing in captures of interlaced
    programs, and in about every other capture of a 59.94 Hz progressive one.)"""
    d=open(f,'rb').read(); n=len(d)//188
    import collections
    pk=collections.Counter(((d[i*188+1]&0x1f)<<8)|d[i*188+2] for i in range(n))
    vpid=max((k for k in pk if k not in (0,0x1fff)),key=lambda k:pk[k])
    def ts(b): return ((b[0]>>1)&7)<<30|b[1]<<22|(b[2]>>1)<<15|b[3]<<7|b[4]>>1
    pes=[];cur=None
    for i in range(n):
        p=d[i*188:(i+1)*188]
        if (((p[1]&0x1f)<<8)|p[2])!=vpid: continue
        afc=(p[3]>>4)&3; off=4
        if afc&2: off=5+p[4]
        if not afc&1: continue
        pay=p[off:]
        if p[1]&0x40 and pay[:3]==b'\0\0\1':
            cur=[ts(pay[9:14]) if pay[7]&0x80 else None,bytearray(pay[9+pay[8]:])]; pes.append(cur)
        elif cur: cur[1]+=pay
    out=[]
    for pts,e in pes:
        e=bytes(e); i=e.find(b'\0\0\1\xb2GA94\x03')
        if i<0 or pts is None: continue
        c=e[i+9]&0x1f; cc=e[i+11:i+11+3*c]
        if any(len(cc[3*k:3*k+3])==3 and cc[3*k]&7==4 and cc[3*k+1]&0x7f==0x14 and cc[3*k+2]&0x7f==0x2f for k in range(c)):
            out.append(pts/90000)
    # (the command is sent twice, and the pictures are in coding order: the earliest counts)
    first=[]
    for t in sorted(out):
        if not first or t-first[-1]>0.5: first.append(t)
    return first
v=run(['ffprobe','-v','error','-f','lavfi','movie=%s,signalstats'%f,'-show_entries','frame=pts_time:frame_tags=lavfi.signalstats.YAVG','-of','csv=p=0'])
fl=[];prev=0
for l in v.splitlines():
    p=l.split(',')
    try: t=float(p[0]); y=float(p[1])
    except: continue
    if y>120 and prev<=120: fl.append(t)
    prev=y
a=run(['ffprobe','-v','error','-f','lavfi','amovie=%s,asetnsamples=48,astats=metadata=1:reset=1'%f,'-show_entries','frame=pts_time:frame_tags=lavfi.astats.Overall.RMS_level','-of','csv=p=0'])
bp=[];prev=-99;quiet=0
for l in a.splitlines():
    p=l.split(',')
    try: t=float(p[0]); r=float(p[1]) if p[1] not in('-inf','') else -120
    except: continue
    if r>-40 and quiet>300: bp.append(t)
    quiet = 0 if r>-40 else quiet+1
cues=shown(f)
print("flashes",len(fl),"beeps",len(bp),"captions",len(cues))
# pair each beep with the nearest flash
d=[]
for b in bp:
    n=min(fl,key=lambda x:abs(x-b)) if fl else None
    if n is not None and abs(n-b)<0.5: d.append((b-n)*1000)
if d:
    d.sort(); print("audio minus video (beep onset - flash frame PTS), ms: min %.0f median %.0f max %.0f  (n=%d)"%(d[0],d[len(d)//2],d[-1],len(d)))
ds=[(c-min(fl,key=lambda x:abs(x-c)))*1000 for c in cues] if fl else []
if ds: print("caption minus flash (the picture a caption appears with - nearest flash), ms: min %.0f max %.0f  (n=%d)"%(min(ds),max(ds),len(ds)))
