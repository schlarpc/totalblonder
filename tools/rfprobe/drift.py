#!/usr/bin/env python3
"""How early each PES packet of a captured program arrives: PTS minus the PCR then, per PID,
one sample every 8 s.

usage: drift.py FILE.ts

A value that falls steadily and jumps back is the modulator's buffer filling and being
dropped (SPEC section 10.5); steady values are what a healthy carrier gives.
"""
import sys
f=open(sys.argv[1],'rb').read(); n=len(f)//188
def ts(b): return ((b[0]>>1)&7)<<30|b[1]<<22|(b[2]>>1)<<15|b[3]<<7|b[4]>>1
last=None; first=None; out={}
for i in range(n):
    p=f[i*188:(i+1)*188]; pid=((p[1]&0x1f)<<8)|p[2]; afc=(p[3]>>4)&3; off=4
    if afc&2:
        if p[4]>=7 and p[5]&0x10:
            b=p[6:12]; last=((b[0]<<25|b[1]<<17|b[2]<<9|b[3]<<1|b[4]>>7)*300+((b[4]&1)<<8|b[5]))/27e6
            if first is None: first=last
        off=5+p[4]
    if afc&1 and p[1]&0x40 and last is not None:
        pay=p[off:]
        if pay[:3]==b'\0\0\1' and len(pay)>14 and pay[7]&0x80:
            pts=ts(pay[9:14])/90000; out.setdefault(pid,[]).append((last-first,(pts-last)*1000))
for pid,v in out.items():
    line=[]; nxt=0
    for t,d in v:
        if t>=nxt: line.append("%d:%.0f"%(t,d)); nxt=t+8
    print(hex(pid),"t(s):pts-pcr(ms)", " ".join(line[:26]))
