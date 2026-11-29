#!/usr/bin/env python3
"""Continuity-counter and transport-error counts of a captured transport stream.

usage: continuity.py FILE.ts
"""
import sys,collections
f=open(sys.argv[1],'rb').read(); n=len(f)//188
last={}; err=collections.Counter(); tei=0; pk=collections.Counter(); where=[]
for i in range(n):
    p=f[i*188:(i+1)*188]
    if p[0]!=0x47: err['sync']+=1; continue
    pid=((p[1]&0x1f)<<8)|p[2]; pk[pid]+=1
    if p[1]&0x80: tei+=1
    if pid==0x1fff: continue
    afc=(p[3]>>4)&3; cc=p[3]&15
    if afc&1:
        if pid in last and cc!=((last[pid]+1)&15):
            disc = afc&2 and p[4]>0 and p[5]&0x80
            if not disc: err[pid]+=1; where.append((i,pid))
        last[pid]=cc
print("packets",n,"tei",tei,"cc_errors",dict(err)); print("pids",{hex(k):v for k,v in pk.items()}); print("first errors at packet", where[:12])
