#!/usr/bin/env bash
# Makes dvd_like.m2v: MPEG-2 with the structure of a DVD title, from synthetic pictures (no
# DVD content). 720x480 interlaced 29.97, 4:3, MP@ML, bit_rate 8 Mbit/s, vbv_buffer_size 112,
# a sequence header every group, four sequences each ended by sequence_end_code:
#   a  3 s of 23.976 film, 3:2 soft telecine (mpeg2enc -p: repeat_first_field and
#      top_field_first on progressive frames), 18-picture open groups after the first
#   b  3 s of interlaced video, top field first (ffmpeg), 15-picture open groups
#   c  2 s of film as a
#   b  again
# mpeg2enc writes video_format 2 (NTSC) in its sequence display extension; SCTE 43 Table 5
# allows only 0, so the extension is changed to 0 here (a DVD stream with 2 is refused by
# BC-VIDEO-FORMAT, which the test checks by changing it back).
# needs: ffmpeg, mpeg2enc (nix shell nixpkgs#ffmpeg nixpkgs#mjpegtools)
set -euo pipefail
out=$(cd "$(dirname "$0")" && pwd)/dvd_like.m2v
t=$(mktemp -d); trap 'rm -rf "$t"' EXIT; cd "$t"
box() { echo "color=c=$1:s=720x480:r=$2:d=$3,drawbox=x='mod(t*$4\,640)':y=$5:w=64:h=64:color=$6:t=fill"; }
ffmpeg -v error -f lavfi -i "$(box 0x606060 24000/1001 3 144 200 white)" -pix_fmt yuv420p -f yuv4mpegpipe a.y4m
ffmpeg -v error -f lavfi -i "$(box 0x406080 24000/1001 2 144 100 yellow)" -pix_fmt yuv420p -f yuv4mpegpipe c.y4m
for x in a c; do
  mpeg2enc -v 0 -f 3 -s -p -n n -a 2 -g 12 -G 18 -R 2 -b 8000 -V 230 -q 8 -o $x.m2v < $x.y4m
done
ffmpeg -v error -f lavfi -i "$(box 0x806040 30000/1001 3 240 300 cyan)" -vf setfield=tff \
  -c:v mpeg2video -flags +ilme+ildct -top 1 -g 15 -bf 2 -q:v 6 -maxrate 8M -bufsize 1835008 \
  -aspect 4:3 -profile:v 4 -level:v 8 -f mpeg2video b.m2v
printf '\x00\x00\x01\xb7' >> b.m2v
cat a.m2v b.m2v c.m2v b.m2v > all.m2v
# sequence_display_extension: '0010' video_format '010' colour_description '1' -> video_format 0
python3 -c "import sys; d=open('all.m2v','rb').read(); open(sys.argv[1],'wb').write(d.replace(b'\x00\x00\x01\xb5\x25', b'\x00\x00\x01\xb5\x21'))" "$out"
