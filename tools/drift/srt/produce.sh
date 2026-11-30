#!/usr/bin/env bash
# usage: produce.sh PPM SECONDS
# Sends loop.ts (the first 32.032 s of sync.ts, see make_loop.sh) in a seamless loop as MPEG-TS
# over SRT (caller) for SECONDS, from a clock PPM parts per million fast. See pace.py.
cd "$(dirname "$0")"
[ -f loop.ts ] || ./make_loop.sh
exec python3 pace.py loop.ts 32.032 "$1" "$2" "${DEST:-srt://127.0.0.1:9100}"
