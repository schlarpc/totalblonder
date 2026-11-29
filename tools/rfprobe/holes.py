#!/usr/bin/env python3
"""Gaps in a program's PCR as a receiver gets it, with the time of each.

usage: holes.py URL SECONDS LABEL
  URL: an HDHomeRun stream, http://<tuner>:5004/auto/ch<Hz>-<program>  (no query)

A gap of about half a second with no continuity error is the EQAM-420B dropping its buffer
(one count of its "Timestamp Error Count"; SPEC section 10.5). Prints nothing until one comes.
"""
import sys,time,urllib.request,datetime
url,secs,label=sys.argv[1],int(sys.argv[2]),sys.argv[3]
r=urllib.request.urlopen(url+"?duration=%d"%secs,timeout=20); buf=b''; last=None; lastcc={}; n=0; t0=time.time(); ccerr=0
while True:
    d=r.read(188*348)
    if not d: break
    buf+=d
    while len(buf)>=188:
        p=buf[:188]; buf=buf[188:]; n+=1
        if p[0]!=0x47: continue
        pid=((p[1]&0x1f)<<8)|p[2]; afc=(p[3]>>4)&3
        if afc&1 and pid!=0x1fff:
            cc=p[3]&15
            if pid in lastcc and cc!=((lastcc[pid]+1)&15): ccerr+=1
            lastcc[pid]=cc
        if afc&2 and p[4]>=7 and p[5]&0x10:
            b=p[6:12]; pcr=(b[0]<<25|b[1]<<17|b[2]<<9|b[3]<<1|b[4]>>7)*300+((b[4]&1)<<8|b[5])
            if last is not None and (pcr-last>27000*60 or pcr<last):
                print(label,datetime.datetime.now(datetime.timezone.utc).strftime("%H:%M:%S.%f")[:-3],"pcr gap %.1f ms"%((pcr-last)/27000),"cc errors so far",ccerr,flush=True)
            last=pcr
print(label,"done: packets",n,"cc errors",ccerr,"seconds",round(time.time()-t0),flush=True)
