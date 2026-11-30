#!/usr/bin/env bash
# One seamless loop of sync.ts: 2880 pictures = 3003 AC-3 frames = 96.096 s (96 beeps), both streams copied.
set -eu; cd "$(dirname "$0")"
ffmpeg -nostdin -v error -y -i sync.ts -map 0:v -c copy -frames:v 2880 -f flv loop_v.flv
ffmpeg -nostdin -v error -y -i sync.ts -map 0:a -c copy -frames:a 3003 -f ac3 loop_a.ac3
