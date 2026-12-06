#!/usr/bin/env python3
"""gen_rf.py CARRIERS CLIPS MEDIA [sd] > rfN.toml : a full-plant scale configuration, every carrier
sent to the modulator (16 carriers of four programs = 64) and every carrier asked for more
than it holds, so that the statmux fills it: per carrier 1080i (15 Mbit/s at most), two 720p
(12 and 10) and 480i (5) against 38.8 Mbit/s. The 1080i programs take real films and the HD
test clips, the last two programs a noisy 480p clip (cheap to decode, costly to code).
CLIPS: the directory of the test clips (h264_*.ts, hard480.ts); MEDIA: that of the films, or
"unique": every program then plays a clip of its own, CLIPS/uNN.ts (tools/rfprobe/unique.sh
makes them: a noisy 480p picture that carries the program's index as bars, text and a tone,
which tools/rfprobe/identify.py reads back from a capture), NN = 4 * (carrier - 1) + program - 1.
With "sd" a carrier is one 720p program (12 Mbit/s at most) and three 480i (9 each): a quarter
of the coding work, for a card that does not hold the HD line-up (the RTX 2000 Ada: four
ticks in ten late, eleven 1080i programs stepped down, 2026-12-02).
Run on nixark as tools/scale/gate.sh says, with
PROPS="-p LoadCredential=eqam:/run/agenix/nixark-eqam": the supervisor writes the box's
stream table (mode "apply")."""
import sys

n, clips, media = int(sys.argv[1]), sys.argv[2], sys.argv[3]
sd = sys.argv[4:] == ["sd"]
HD = [f"{media}/peaks.ts", f"{media}/xfiles.ts", f"{clips}/h264_1080i.ts", f"{media}/spirited.ts",
      f"{clips}/h264_1080p30.ts", f"{media}/parasite.ts", f"{clips}/hevc10_1080p30.ts", f"{media}/sopranos.ts"]
P720 = [f"{clips}/h264_720p60.ts", f"{media}/sync.ts"]
SD = [f"{clips}/hard480.ts", f"{clips}/mpeg2_480i.ts"]
print('''[defaults]
audio = [{ language = "eng", layout = "stereo", rate_kbps = 192 }]

[output]
self_check = true

[[output.interface]]
address = "10.42.20.1"
modulator_port = 1
multicast_ttl = 1

[[output.interface]]
address = "10.42.21.1"
modulator_port = 2
multicast_ttl = 1

[modulator]
enabled = true
url = "http://10.42.0.184"
credentials_file = "/run/credentials/tb-scale.service/eqam"

[modulator_plan]
level_dbmv = 40
mode = "apply"
''')
for first in (2, 10, 6, 140):
    print(f"[[modulator_plan.rf_module]]\ncarriers_on = [true, true, true, true]\nfirst_rf_channel = {first}\n")
print('''[gpu]
index = 0

[statmux]
enabled = true

[control]
bind = "127.0.0.1:8191"
''')
inputs = []
for c in range(1, n + 1):
    print(f'[[carrier]]\nid = {c}\ndestination = "udp://239.10.0.{c}:5000"\n')
    progs = [("1080i", 15000, 4000, HD[(c - 1) % len(HD)]),
             ("720p", 12000, 3000, P720[(c - 1) % len(P720)]),
             ("720p", 10000, 3000, SD[0]),
             ("480i", 5000, 1500, SD[(c - 1) % len(SD)])]
    if sd:
        progs = [("720p", 12000, 3000, P720[0])] + [("480i", 9000, 1500, SD[0])] * 3
    for k, (fmt, hi, lo, path) in enumerate(progs, 1):
        i = len(inputs)
        inputs.append(f"{clips}/u{i:02d}.ts" if media == "unique" else path)
        print(f'  [[carrier.program]]\n  number = {k}\n  id = "s{i}"\n  short_name = "S{i}"\n'
              f'  virtual_channel = "{100 + c}.{k}"\n  source_id = {i + 1}\n  live_input = "in{i}"\n'
              f'  video = {{ format = "{fmt}", max_kbps = {hi}, min_kbps = {lo} }}\n')
for i, path in enumerate(inputs):
    print(f'[[input.file]]\nid = "in{i}"\npath = "{path}"\n')
print('[tuning.gpu]\nkind = "cuda"\n\n[tuning.decode]\ninputs_per_worker = 8')
