#!/usr/bin/env bash
# usage: produce.sh PPM SECONDS [udp|rtp]   (env FRAMING=udp|rtp, LOOP=continuous|gap|jump, DEST=host:port)
# Sends sync.ts, looped, to the ts_udp input as if the producer's clock ran PPM fast.
cd "$(dirname "$0")"
FRAMING=${3:-${FRAMING:-udp}} exec python3 ./sender.py "$1" "$2"
