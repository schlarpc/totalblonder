#!/usr/bin/env bash
# Lip sync of one program fed by a producer whose clock is off by PPM, over time, on this
# machine (the server and the producer both here, over loopback).
# usage: run.sh PROTO PPM SECONDS [FORMAT=1080i]     PROTO: rtmp | srt | ts_udp | hls
#   env BIN: the server binary; TB_AVWORKER: the decoder worker; CLOCK=follow|lock
#   ([video] input_clock); CTL: control port (8193); DEVICE: [video] device (hip)
# Each PROTO directory has input.toml (the [[input]] table, id = "in0") and produce.sh
# (PPM SECONDS: sends the sync clip to the server, its clock PPM parts per million fast).
# None of them uses ffmpeg's -readrate: it runs about 100 ppm slow whatever it is asked.
# The clip is sync.ts here (made by ../rfprobe/make_sync_clip.sh if it is not there).
# Prints sound minus picture (../rfprobe/sync.py) for every 20 s of the server's output.
set -u; cd "$(dirname "$0")"
PROTO=$1; PPM=$2; S=$3; FMT=${4:-1080i}
: "${BIN:?the server binary}" "${TB_AVWORKER:?the decoder worker}"; export TB_AVWORKER
[ -f sync.ts ] || bash ../rfprobe/make_sync_clip.sh
ln -sf ../sync.ts "$PROTO/sync.ts"; cd "$PROTO"
O=out_${PPM}_${CLOCK:-follow}; rm -rf $O; mkdir -p $O
cat > $O/server.toml <<T
[output]
self_check = false
[video]
device = "${DEVICE:-hip}"
gpu = 0
input_clock = "${CLOCK:-follow}"
[control]
bind = "127.0.0.1:${CTL:-8193}"
[[carrier]]
id = 1
destination = "file:$PWD/$O/out.ts"
  [[carrier.program]]
  number = 1
  service = "s0"
  video = { format = "$FMT", max_kbps = 8000, min_kbps = 3000 }
  audio = [ { language = "eng", layout = "stereo", kbps = 192 } ]
  live = "in0"
[[service]]
id = "s0"
name = "S0"
channel = "100.1"
source_id = 1
${EXTRA:-}
$(cat input.toml)
T
$BIN --config $O/server.toml --check || exit 1
$BIN --config $O/server.toml --duration $((S+8)) > $O/server.log 2>&1 &
SP=$!; sleep 3
bash ./produce.sh "$PPM" "$S" > $O/produce.log 2>&1 &
PP=$!
wait $SP; kill $PP 2>/dev/null; wait $PP 2>/dev/null
echo "ppm=$PPM format=$FMT  (sound minus picture, ms: median (min..max) per 20 s window; repeats/drops from the server)"
for t in $(seq 10 20 $((S-20))); do
  ffmpeg -nostdin -v error -y -ss $t -t 20 -i $O/out.ts -map 0:p:1 -c copy -f mpegts $O/w.ts 2>/dev/null
  r=$(python3 ../../rfprobe/sync.py $O/w.ts 2>/dev/null | sed -n 's/.*audio minus.*ms: min \(-\?[0-9]*\) median \(-\?[0-9]*\) max \(-\?[0-9]*\).*(n=\([0-9]*\))/\2 (\1..\3) n=\4/p')
  echo "  t=${t}s  ${r:-no live picture/sound}"
done
grep -E "source.switch|session|WARN|ERROR" $O/server.log | grep -vE "drmGetDevice|Vaapi|core files|real-time|ended after its deadline" | cut -c1-180 | head -12
