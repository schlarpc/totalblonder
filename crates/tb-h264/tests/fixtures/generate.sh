#!/usr/bin/env bash
# Regenerates the H.264 test streams of this directory with ffmpeg and libx264.
#
#   nix shell --inputs-from . nixpkgs#ffmpeg -c crates/tb-h264/tests/fixtures/generate.sh
#
# The streams are small on purpose (high CRF, few frames): the tests read their headers,
# not their pictures. Encoder versions change the bytes; the tests check structure and
# facts, which do not depend on the version.
set -euo pipefail
cd "$(dirname "$0")"

common=(-hide_banner -loglevel error -y)
src() { echo "-f lavfi -i testsrc2=size=$1:rate=$2"; }

# 720x480 progressive 29.97, High@3.0, B-pyramid, AUD, NAL HRD (VBR), full VUI: meant to
# satisfy every rule (SCTE 128-1 Table 9A row 720x480 4:3 P).
# shellcheck disable=SC2046
ffmpeg "${common[@]}" $(src 720x480 30000/1001) -frames:v 45 -vf setsar=10/11 -pix_fmt yuv420p \
  -c:v libx264 -profile:v high -level 30 -preset veryfast -crf 48 -bf 2 -refs 6 \
  -x264-params "keyint=15:min-keyint=15:scenecut=0:aud=1:nal-hrd=vbr:vbv-maxrate=4000:vbv-bufsize=4000:colorprim=smpte170m:transfer=smpte170m:colormatrix=smpte170m" \
  -bsf:v h264_metadata=chroma_sample_loc_type=0:fixed_frame_rate_flag=1 -f h264 sd_ibbp_hrd.264

# 1920x1080 interlaced 29.97 (MBAFF, top field first), Main@4.0 (ultrafast drops the High
# tools), pic_struct, AUD, NAL HRD.
hd1080i() {
  # shellcheck disable=SC2046
  ffmpeg "${common[@]}" $(src 1920x1080 30000/1001) -frames:v "$1" -vf "$2" -pix_fmt yuv420p \
    -c:v libx264 -profile:v high -level 40 -preset ultrafast -crf 51 -bf 2 -refs 4 -flags +ildct+ilme \
    -x264-params "tff=1:keyint=4:min-keyint=4:scenecut=0:aud=1:pic-struct=1:nal-hrd=vbr:vbv-maxrate=20000:vbv-bufsize=20000:colorprim=bt709:transfer=bt709:colormatrix=bt709" \
    -bsf:v h264_metadata=chroma_sample_loc_type=0:fixed_frame_rate_flag=1 -f h264 "$3"
}
hd1080i 8 setfield=tff,setsar=1/1 hd1080i_mbaff.264
# The same without the field order on the frames: x264 then writes pic_struct 3 (top field
# first) with delta_pic_order_cnt_bottom −1 (bottom field first), which Table D-1 forbids.
hd1080i 4 setsar=1/1 hd1080i_mbaff_poc_mismatch.264

# 720x480 23.976 progressive (SCTE frame rate code 1: time_scale 48000, num_units_in_tick
# 1001), AUD, no HRD. (x264's soft pull-down is an option of its command line program, not
# of the library, so the 3:2 pull-down tests build pic_struct themselves.)
# shellcheck disable=SC2046
ffmpeg "${common[@]}" $(src 720x480 24000/1001) -frames:v 8 -vf setsar=10/11 -pix_fmt yuv420p \
  -c:v libx264 -profile:v high -level 30 -preset veryfast -crf 48 -bf 2 -refs 4 \
  -x264-params "keyint=8:min-keyint=8:scenecut=0:aud=1" -f h264 sd_23976p.264

# 720x480 open GOP: non-IDR I pictures with a recovery point SEI; Main profile.
# shellcheck disable=SC2046
ffmpeg "${common[@]}" $(src 720x480 30000/1001) -frames:v 30 -vf setsar=10/11 -pix_fmt yuv420p \
  -c:v libx264 -profile:v main -level 30 -preset veryfast -crf 48 -bf 2 -refs 3 \
  -x264-params "keyint=12:min-keyint=12:scenecut=0:aud=1:open-gop=1" \
  -f h264 sd_opengop.264

# 1280x720 59.94 progressive (time_scale 120000), no B pictures, no AUD, CAVLC; ultrafast
# makes it Constrained Baseline.
# shellcheck disable=SC2046
ffmpeg "${common[@]}" $(src 1280x720 60000/1001) -frames:v 6 -pix_fmt yuv420p \
  -c:v libx264 -profile:v high -level 40 -preset ultrafast -crf 51 -bf 0 -coder 0 \
  -x264-params "keyint=60:scenecut=0" -f h264 hd720p_baseline.264

# 352x288 25 Hz Baseline: outside every cable rule (profile, level, size, rate, AUD).
# shellcheck disable=SC2046
ffmpeg "${common[@]}" $(src 352x288 25) -frames:v 10 -pix_fmt yuv420p \
  -c:v libx264 -profile:v baseline -level 20 -preset ultrafast -crf 45 \
  -f h264 cif_baseline.264

# The same SD stream in an MP4 (length-prefixed NAL units, avcC), for the framing tests.
ffmpeg "${common[@]}" -i sd_ibbp_hrd.264 -c copy -frames:v 15 sd_ibbp_hrd.mp4

ls -l ./*.264 ./*.mp4
