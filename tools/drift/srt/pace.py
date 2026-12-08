#!/usr/bin/env python3
"""A producer whose clock is PPM parts per million fast.
usage: pace.py FILE.ts PERIOD_S PPM SECONDS DEST     DEST: srt://HOST:PORT[?streamid=ID&passphrase=P] (streamid in0 by default) or a file path
Sends FILE.ts in a loop as MPEG-TS, 7 packets a datagram. Each loop's PCR/PTS/DTS are moved on by
PERIOD_S (the clip's exact length), continuity counters run on, so the stream has no seam.
A packet whose (interpolated) PCR is p leaves at t0 + (p - p0) / (1 + PPM/1e6) on CLOCK_MONOTONIC.
Prints its own schedule check on stderr."""
import sys,time,ctypes,socket,struct
f,period,ppm,secs,dest=sys.argv[1],float(sys.argv[2]),float(sys.argv[3]),float(sys.argv[4]),sys.argv[5]
d=open(f,'rb').read(); n=len(d)//188
P90=round(period*90000); assert abs(P90-period*90000)<1e-6
def pcr_of(p):
    if (p[3]&0x20) and p[4]>=7 and (p[5]&0x10):
        b=p[6:12]; return (b[0]<<25|b[1]<<17|b[2]<<9|b[3]<<1|b[4]>>7)*300+((b[4]&1)<<8|b[5])
pk=[d[i*188:(i+1)*188] for i in range(n)]
pcrs=[(i,pcr_of(p)) for i,p in enumerate(pk) if pcr_of(p) is not None]
# time of each packet, 27 MHz, by interpolation between PCRs (extrapolated at the ends)
tm=[0.0]*n
for (i0,c0),(i1,c1) in zip(pcrs,pcrs[1:]):
    for i in range(i0,i1+1): tm[i]=c0+(c1-c0)*(i-i0)/(i1-i0)
r=(pcrs[-1][1]-pcrs[0][1])/(pcrs[-1][0]-pcrs[0][0])
for i in range(0,pcrs[0][0]): tm[i]=pcrs[0][1]-(pcrs[0][0]-i)*r
for i in range(pcrs[-1][0],n): tm[i]=pcrs[-1][1]+(i-pcrs[-1][0])*r
p0=tm[0]
def put_ts(b,o,add):
    v=((b[o]>>1)&7)<<30|b[o+1]<<22|(b[o+2]>>1)<<15|b[o+3]<<7|b[o+4]>>1
    v=(v+add)&((1<<33)-1)
    b[o]=(b[o]&0xf1)|((v>>30)&7)<<1; b[o+1]=(v>>22)&0xff; b[o+2]=((v>>15)&0x7f)<<1|1; b[o+3]=(v>>7)&0xff; b[o+4]=(v&0x7f)<<1|1
cc={}
def shifted(p,k):
    b=bytearray(p); pid=((b[1]&0x1f)<<8)|b[2]; afc=(b[3]>>4)&3; add=k*P90
    if afc&1:
        c=cc.get(pid,-1); c=(c+1)&15; cc[pid]=c; b[3]=(b[3]&0xf0)|c
    if add:
        if (afc&2) and b[4]>=7 and (b[5]&0x10):
            base=(b[6]<<25|b[7]<<17|b[8]<<9|b[9]<<1|b[10]>>7); ext=((b[10]&1)<<8)|b[11]
            base=(base+add)&((1<<33)-1)
            b[6]=(base>>25)&0xff;b[7]=(base>>17)&0xff;b[8]=(base>>9)&0xff;b[9]=(base>>1)&0xff;b[10]=((base&1)<<7)|0x7e|(ext>>8);b[11]=ext&0xff
        if (b[1]&0x40) and (afc&1):
            o=4+((1+b[4]) if afc&2 else 0)
            if b[o:o+3]==b'\0\0\1' and b[o+3]>=0xbd and b[o+3]!=0xbe and b[o+3]!=0xbf:
                fl=b[o+7]
                if fl&0x80: put_ts(b,o+9,add)
                if fl&0x40: put_ts(b,o+14,add)
    return bytes(b)
if dest.startswith('srt://'):
    host,port=dest[6:].split('?')[0].split(':')
    import glob, os
    L=ctypes.CDLL(os.environ.get('LIBSRT') or (glob.glob('/nix/store/*-srt-1.*/lib*/libsrt.so.1*') + ['libsrt.so.1'])[0])
    L.srt_startup(); s=L.srt_create_socket()
    def opt(o,v):
        x=ctypes.c_int(v); assert L.srt_setsockflag(s,o,ctypes.byref(x),4)==0
    def sopt(o,v):
        b=v.encode(); assert L.srt_setsockflag(s,o,ctypes.c_char_p(b),len(b))==0
    q=dict(x.split('=',1) for x in (dest.split('?',1)+[''])[1].split('&') if '=' in x)
    def opts():
        opt(23,200)  # SRTO_LATENCY, ms
        sopt(46,q.get('streamid','in0'))  # SRTO_STREAMID: the server's SRT listener routes by it
        if 'passphrase' in q: sopt(26,q['passphrase'])  # SRTO_PASSPHRASE
    opts()
    sa=struct.pack('=HH4s8x',socket.AF_INET,socket.htons(int(port)),socket.inet_aton(host))
    for _ in range(50):
        if L.srt_connect(s,sa,len(sa))==0: break
        time.sleep(0.2); L.srt_close(s); s=L.srt_create_socket(); opts()
    else: sys.exit("srt connect failed")
    def send(b):
        if L.srt_send(s,b,len(b))<0: sys.exit("srt send failed: %s"%ctypes.string_at(L.srt_getlasterror_str()).decode())
    def close(): time.sleep(0.5); L.srt_close(s); L.srt_cleanup()
else:
    o=open(dest,'wb'); send=o.write; close=o.close
rate=1+ppm/1e6; t0=time.monotonic()+0.05; late=0.0; sent=0; k=0; first=last=None
while True:
    for i in range(0,n,7):
        media=(tm[i]-p0)/27e6+k*period
        due=t0+media/rate
        if due-t0>secs: break
        w=due-time.monotonic()
        if w>0: time.sleep(w)
        now=time.monotonic(); late=max(late,now-due)
        if first is None: first=(now,media)
        last=(now,media)
        send(b''.join(shifted(p,k) for p in pk[i:i+7])); sent+=1
    else:
        k+=1; continue
    break
close()
w=last[0]-first[0]; m=last[1]-first[1]
print("sent %d datagrams, %d loops; media %.6f s in wall %.6f s: %+.1f ppm (asked %+.1f); latest send %.2f ms after its time"%(sent,k,m,w,(m/w-1)*1e6,ppm,late*1e3),file=sys.stderr)
