#!/usr/bin/env python3
"""RTMP publisher with a clock that is PPM fast.

usage: rtmppub.py HOST PORT APP KEY PPM SECONDS [--dump DIR]

Sends loop_v.flv (H.264, FLV tags as ffmpeg -c copy wrote them) and loop_a.ac3 (AC-3 frames,
as Enhanced RTMP v2 audio: 0x91 'ac-3' + one syncframe) in a seamless 96.096 s loop.
Timestamps are nominal (ms). The message with timestamp t is sent at wall time
t0 + t / (1 + PPM/1e6) on CLOCK_MONOTONIC: the producer's clock runs PPM fast.
Prints one line per 10 s: wall seconds, media seconds sent, measured ppm, worst lateness.
With --dump DIR, also writes what it sent: DIR/sent_v.flv, DIR/sent_a.ac3, DIR/sent_a.t0 (ms of
the first audio message), DIR/sent.csv (wall_s,kind,timestamp_ms per message).
"""
import sys, socket, struct, time, os, threading

host, port, app, key, ppm, secs = sys.argv[1], int(sys.argv[2]), sys.argv[3], sys.argv[4], float(sys.argv[5]), float(sys.argv[6])
dump = sys.argv[sys.argv.index('--dump') + 1] if '--dump' in sys.argv else None
here = os.path.dirname(os.path.abspath(__file__))
LOOP_MS = 96096          # 2880 pictures at 30000/1001 = 3003 AC-3 frames of 32 ms
A0_MS = 61               # sync.ts: sound starts at 1.4614 s, the first picture's DTS is 1.4000 s

# --- the loop's messages: (timestamp ms, type 8/9, body) in timestamp order
def flv_tags(path):
    d = open(path, 'rb').read(); p = 9 + 4; out = []
    while p + 11 <= len(d):
        typ = d[p]; n = int.from_bytes(d[p+1:p+4], 'big')
        ts = int.from_bytes(d[p+4:p+7], 'big') | d[p+7] << 24
        out.append((ts, typ, d[p+11:p+11+n])); p += 11 + n + 4
    return out
tags = [t for t in flv_tags(os.path.join(here, 'loop_v.flv')) if t[1] == 9]
seq = [t for t in tags if t[2][1] == 0]           # AVC sequence header
vid = [t for t in tags if t[2][1] == 1]
assert len(seq) == 1 and len(vid) == 2880, (len(seq), len(vid))
a = open(os.path.join(here, 'loop_a.ac3'), 'rb').read()
FR = 768                                           # 192 kb/s at 48 kHz: 768 bytes per syncframe
assert len(a) == 3003 * FR and all(a[i:i+2] == b'\x0b\x77' for i in range(0, len(a), FR))
aud = [(A0_MS + 32 * j, 8, b'\x91ac-3' + a[j*FR:(j+1)*FR]) for j in range(3003)]
def forever(one):
    k = 0
    while True:
        for ts, typ, body in one: yield (ts + k * LOOP_MS, typ, body)
        k += 1
import heapq
stream = heapq.merge(forever(vid), forever(aud), key=lambda t: (t[0], t[1]))   # each track in order, for ever

# --- RTMP
def amf(*vals):
    b = b''
    for v in vals:
        if v is None: b += b'\x05'
        elif isinstance(v, str): b += b'\x02' + struct.pack('>H', len(v)) + v.encode()
        elif isinstance(v, (int, float)): b += b'\x00' + struct.pack('>d', v)
        elif isinstance(v, dict):
            b += b'\x03'
            for k, x in v.items(): b += struct.pack('>H', len(k)) + k.encode() + amf(x)
            b += b'\x00\x00\x09'
    return b
CHUNK = 1 << 20
def msg(csid, typ, stream, ts, body):
    """One message as one type-0 chunk (chunk size is 1 MiB), with the extended timestamp."""
    assert len(body) <= CHUNK
    h = bytes([csid]) + (min(ts, 0xFFFFFF)).to_bytes(3, 'big') + len(body).to_bytes(3, 'big') + bytes([typ]) + stream.to_bytes(4, 'little')
    if ts >= 0xFFFFFF: h += ts.to_bytes(4, 'big')
    return h + body

s = socket.create_connection((host, port)); s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
c1 = bytes(8) + os.urandom(1528); s.sendall(b'\x03' + c1)
def rd(n):
    b = b''
    while len(b) < n:
        x = s.recv(n - len(b))
        if not x: raise SystemExit('server closed during handshake')
        b += x
    return b
s0s1s2 = rd(1 + 1536 + 1536); s.sendall(s0s1s2[1:1537])
got = bytearray()
def drain():
    while True:
        try: x = s.recv(65536)
        except OSError: return
        if not x: return
        got.extend(x)
threading.Thread(target=drain, daemon=True).start()
def wait_for(word, what):
    t = time.monotonic()
    while word not in got:
        if time.monotonic() - t > 5: raise SystemExit('no %s from the server: %r' % (what, bytes(got[-200:])))
        time.sleep(0.01)
s.sendall(msg(2, 1, 0, 0, struct.pack('>I', CHUNK)))
s.sendall(msg(3, 20, 0, 0, amf('connect', 1, {'app': app, 'type': 'nonprivate', 'flashVer': 'FMLE/3.0 (compatible; drift)', 'tcUrl': 'rtmp://%s:%d/%s' % (host, port, app)})))
wait_for(b'NetConnection.Connect.Success', 'connect result')
s.sendall(msg(3, 20, 0, 0, amf('releaseStream', 2, None, key)) + msg(3, 20, 0, 0, amf('FCPublish', 3, None, key)) + msg(3, 20, 0, 0, amf('createStream', 4, None)))
time.sleep(0.2)
s.sendall(msg(4, 20, 1, 0, amf('publish', 5, None, key, 'live')))
wait_for(b'NetStream.Publish.Start', 'publish start')

if dump:
    os.makedirs(dump, exist_ok=True)
    fv = open(os.path.join(dump, 'sent_v.flv'), 'wb'); fv.write(b'FLV\x01\x01' + (9).to_bytes(4, 'big') + bytes(4))
    fa = open(os.path.join(dump, 'sent_a.ac3'), 'wb'); fc = open(os.path.join(dump, 'sent.csv'), 'w'); a_first = None
    def rec(wall, ts, typ, body):
        global a_first
        fc.write('%.6f,%s,%d\n' % (wall, 'v' if typ == 9 else 'a', ts))
        if typ == 9:
            fv.write(bytes([9]) + len(body).to_bytes(3, 'big') + (ts & 0xFFFFFF).to_bytes(3, 'big') + bytes([ts >> 24]) + bytes(3) + body + (11 + len(body)).to_bytes(4, 'big'))
        else:
            if a_first is None: a_first = ts; open(os.path.join(dump, 'sent_a.t0'), 'w').write(str(ts))
            fa.write(body[5:])

rate = 1 + ppm / 1e6
t0 = time.monotonic()
s.sendall(msg(6, 9, 1, 0, seq[0][2]))
if dump: rec(0.0, 0, 9, seq[0][2])
late = 0.0; nxt = 10.0; last = 0
try:
    for ts, typ, body in stream:
        due = t0 + ts / 1000 / rate
        now = time.monotonic()
        if due - t0 > secs: break
        if due > now: time.sleep(due - now)
        s.sendall(msg(6 if typ == 9 else 5, typ, 1, ts, body))
        w = time.monotonic(); late = max(late, w - due); last = ts
        if dump: rec(w - t0, ts, typ, body)
        if w - t0 >= nxt:
            print('wall %.3f s  media %.3f s  %+.1f ppm  worst lateness %.1f ms' % (w - t0, ts / 1000, (ts / 1000 / (w - t0) - 1) * 1e6, late * 1000), flush=True)
            nxt += 10; late = 0.0
except (BrokenPipeError, ConnectionResetError) as e:
    print('server closed the connection: %s (after %.1f s)' % (e, time.monotonic() - t0), flush=True)
else:
    try: s.sendall(msg(3, 20, 0, 0, amf('FCUnpublish', 6, None, key)) + msg(3, 20, 0, 0, amf('deleteStream', 7, None, 1)))
    except OSError: pass
    time.sleep(0.2)
print('end: wall %.3f s, media %.3f s' % (time.monotonic() - t0, last / 1000), flush=True)
