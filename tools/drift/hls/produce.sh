#!/usr/bin/env bash
# usage: produce.sh PPM SECONDS — a live HLS origin on 127.0.0.1:8780, its clock PPM fast.
# The segments are cut once (seg/): sync.ts six times over (720 s), time stamps continuous.
cd "$(dirname "$0")"
if [ ! -f seg/all.m3u8 ]; then
  mkdir -p seg
  ffmpeg -nostdin -v error -y -stream_loop 5 -i sync.ts -map 0:v:0 -map 0:a:0 -c copy \
    -f hls -hls_time 2 -hls_list_size 0 -hls_segment_filename 'seg/s%04d.ts' seg/all.m3u8
fi
exec python3 ./publish.py "$1" "$2" 8780
