#!/usr/bin/env python3
"""Audio-to-video and caption-to-video offsets of the sync test clip, as captured.

usage: sync.py FILE.ts

The clip has a white frame, a 1 kHz beep and (every fifth second) a caption "CUE n" at the
same instants. Make it and its subtitle file with make_sync_clip.sh, give it to a program as
a file input with `subtitles`, capture the program from a tuner and run this on the capture.
Needs ffmpeg and ffprobe.
"""
import sys,subprocess,re
f=sys.argv[1]
def run(a): return subprocess.run(a,capture_output=True,text=True).stdout
def captions(f): return run(['ffmpeg','-nostdin','-v','error','-f','lavfi','-i','movie=%s[out0+subcc]'%f,'-map','0:s','-f','srt','-'])
# ffmpeg's caption reader finds nothing in about every other capture of a 59.94 Hz progressive
# program (it depends on the picture the file starts with): try again a little further in.
if '-->' not in captions(f):
    import tempfile,os
    data=open(f,'rb').read()
    for skip in (1500,3000,4500,6000):
        t=tempfile.NamedTemporaryFile(suffix='.ts',delete=False); t.write(data[skip*188:]); t.close()
        if '-->' in captions(t.name): f=t.name; break
        os.unlink(t.name)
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
c=captions(f)
cues=[]
for m in re.finditer(r'(\d+):(\d+):(\d+),(\d+) --> (\d+):(\d+):(\d+),(\d+)\n(.*?)\n\n',c,re.S):
    g=m.groups(); s=int(g[0])*3600+int(g[1])*60+int(g[2])+int(g[3])/1000; e=int(g[4])*3600+int(g[5])*60+int(g[6])+int(g[7])/1000
    txt=re.sub(r'<[^>]+>|\{[^}]*\}','',g[8]).strip()
    cues.append((s,e,txt))
print("flashes",len(fl),"beeps",len(bp),"captions",len(cues))
# pair each beep with the nearest flash
d=[]
for b in bp:
    n=min(fl,key=lambda x:abs(x-b)) if fl else None
    if n is not None and abs(n-b)<0.5: d.append((b-n)*1000)
if d:
    d.sort(); print("audio minus video (beep onset - flash frame PTS), ms: min %.0f median %.0f max %.0f  (n=%d)"%(d[0],d[len(d)//2],d[-1],len(d)))
# captions: the movie source rebases time to 0 at the first video frame; flashes are in the same base
t0=float(v.splitlines()[0].split(',')[0]) if v.strip() else 0
fl=[x-t0 for x in fl]
ds=[(s-min(fl,key=lambda x:abs(x-s)))*1000 for s,e,txt in cues] if fl else []
if ds: print("caption minus flash over all %d cues, ms: min %.0f max %.0f; cue numbers: %s"%(len(cues),min(ds),max(ds)," ".join(t.split()[-1] for _,_,t in cues)))
for s,e,txt in []:
    m=re.search(r'CUE (\d+)',txt)
    n=min(fl,key=lambda x:abs(x-s)) if fl else None
    print("caption %-8s shown %.3f..%.3f  nearest flash %.3f  caption-flash %+.0f ms, duration %.2f s"%(txt[:8],s,e,n,(s-n)*1000,e-s))
