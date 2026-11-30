#!/usr/bin/env python3
"""MPEG-TS over UDP or RTP producer whose clock is PPM parts per million fast.

usage: sender.py PPM SECONDS      env: FRAMING=udp|rtp  LOOP=continuous|gap|jump  DEST=127.0.0.1:5600  FILE=sync.ts

Each packet of the file has a media time: the PCR, interpolated by packet index between PCRs.
A packet goes out at wall time t0 + media/(1+PPM/1e6) (CLOCK_MONOTONIC), so the time stamps
are nominal and the delivery rate is scaled. Up to 7 packets a datagram; a datagram is also
closed after a packet with a PCR, so every PCR leaves at its own time.

LOOP=continuous (default): each pass adds the clip's length (the PCR period x PCR count,
120.12 s) to PCR/PTS/DTS and the continuity counters run on, like an encoder that never stops.
The clip's audio is 8 ms longer than its video, so audio is moved 8 ms later on each pass
(pass k: +8*(k%4) ms) and every fourth pass leaves out its last audio PES (one 32 ms frame):
both elementary streams stay gapless. That +8 ms per pass is this producer's own lip sync error.
LOOP=gap: time stamps run on as in continuous, but every pass leaves out its last audio PES and
audio is not moved: the producer's lip sync is 0 on every pass, and its audio has a 24 ms hole
(time stamps step 56 ms instead of 32) once a pass.
LOOP=jump: the file as it is each pass (time stamps jump back 120 s); only the continuity
counters run on.
"""
import os,sys,time,socket,struct
ppm=float(sys.argv[1]); secs=float(sys.argv[2])
framing=os.environ.get('FRAMING','udp'); loop=os.environ.get('LOOP','continuous')
host,port=os.environ.get('DEST','127.0.0.1:5600').rsplit(':',1)
d=open(os.environ.get('FILE',os.path.join(os.path.dirname(os.path.abspath(__file__)),'sync.ts')),'rb').read()
n=len(d)//188
pk=[bytearray(d[i*188:(i+1)*188]) for i in range(n)]
def pid(p): return ((p[1]&0x1f)<<8)|p[2]
def pcr_of(p):
    if (p[3]>>4)&2 and p[4]>0 and p[5]&0x10:
        b=p[6:12]; return ((b[0]<<25)|(b[1]<<17)|(b[2]<<9)|(b[3]<<1)|(b[4]>>7))*300+(((b[4]&1)<<8)|b[5])
def put_pcr(p,v):
    base=(v//300)&((1<<33)-1); ext=v%300
    p[6:12]=bytes([(base>>25)&255,(base>>17)&255,(base>>9)&255,(base>>1)&255,((base&1)<<7)|0x7e|(ext>>8),ext&255])
def get_ts(b): return ((b[0]>>1)&7)<<30|b[1]<<22|(b[2]>>1)<<15|b[3]<<7|b[4]>>1
def put_ts(p,o,v):
    v&=(1<<33)-1
    p[o]=(p[o]&0xf1)|((v>>30)<<1); p[o+1]=(v>>22)&255; p[o+2]=(((v>>15)&0x7f)<<1)|1; p[o+3]=(v>>7)&255; p[o+4]=((v&0x7f)<<1)|1
pcrs=[(i,pcr_of(p)) for i,p in enumerate(pk) if pcr_of(p) is not None]
step=(pcrs[-1][1]-pcrs[0][1])//(len(pcrs)-1)           # 27 MHz ticks between PCRs
period=step*len(pcrs)                                    # the clip's length, 27 MHz ticks
# media time (27 MHz, from the first PCR) of every packet
mt=[0]*n; j=0
for i in range(n):
    while j+1<len(pcrs) and pcrs[j+1][0]<=i: j+=1
    i0,p0=pcrs[j]
    if j+1<len(pcrs): i1,p1=pcrs[j+1]
    else: i1,p1=n+pcrs[0][0],pcrs[0][1]+period
    mt[i]=max(0,p0-pcrs[0][1]+(p1-p0)*(i-i0)//(i1-i0)) if i>=pcrs[0][0] else 0
# audio PID: the PES PID without DTS and with the most PES starts; last audio PES start
import collections
pusi=collections.defaultdict(list)
for i,p in enumerate(pk):
    if p[1]&0x40 and pid(p) not in (0,17,4096): pusi[pid(p)].append(i)
vpid=pcrs[0] and pid(pk[pcrs[0][0]]); apid=[q for q in pusi if q!=vpid][0]
last_audio=pusi[apid][-1]
sock=socket.socket(socket.AF_INET,socket.SOCK_DGRAM); sock.connect((host,int(port)))
cc={}; seq=0; ssrc=0x74627364
rate=1+ppm/1e6
t0=time.monotonic()+0.05; k=0; sent=0; late=0.0
buf=[]; done=False
while not done:
    aoff=(k%4)*720 if loop=='continuous' else 0          # 8 ms steps, 90 kHz
    off90=k*(period//300) if loop!='jump' else 0
    for i in range(n):
        p=bytearray(pk[i]); q=pid(p)
        if (loop=='gap' or (loop=='continuous' and k%4==3)) and q==apid and i>=last_audio: continue
        afc=(p[3]>>4)&3
        if afc&1:
            p[3]=(p[3]&0xf0)|cc.get(q,p[3]&15); cc[q]=((p[3]&15)+1)&15
        haspcr=pcr_of(p) is not None
        if off90 or aoff:
            if haspcr: put_pcr(p,pcr_of(p)+off90*300)
            o=4+(1+p[4] if afc&2 else 0)
            if afc&1 and p[1]&0x40 and p[o:o+3]==b'\0\0\1' and q in pusi:
                add=off90+(aoff if q==apid else 0)
                if p[o+7]&0x80: put_ts(p,o+9,get_ts(p[o+9:o+14])+add)
                if p[o+7]&0x40: put_ts(p,o+14,get_ts(p[o+14:o+19])+add)
        buf.append(bytes(p))
        if len(buf)==7 or haspcr:
            m=k*period+mt[i]                              # media time of the datagram's last packet
            due=t0+m/27e6/rate
            now=time.monotonic()
            if due>now: time.sleep(due-now)
            else: late=max(late,now-due)
            if m/27e6/rate>=secs: done=True; break
            pay=b''.join(buf); buf=[]
            if framing=='rtp':
                pay=struct.pack('>BBHII',0x80,33,seq&0xffff,(m//300)&0xffffffff,ssrc)+pay; seq+=1
            try: sock.send(pay)
            except OSError: pass                           # nobody listening (ICMP refused): keep time
            sent+=1
    k+=1
print("sent %d datagrams, %d passes, framing %s, loop %s, ppm %g, worst lateness %.2f ms"%(sent,k,framing,loop,ppm,late*1000))
