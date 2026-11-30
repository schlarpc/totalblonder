#!/usr/bin/env bash
# produce.sh PPM SECONDS: publish sync.ts (looped, video and AC-3 copied) over RTMP, clock PPM fast.
cd "$(dirname "$0")"
[ -f loop_v.flv ] && [ -f loop_a.ac3 ] || bash ./prep.sh
exec python3 ./rtmppub.py 127.0.0.1 19350 live sync "$1" "$2" ${DUMP:+--dump "$DUMP"}
