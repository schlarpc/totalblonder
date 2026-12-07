#!/usr/bin/env bash
# The scale gate: runs a configuration on nixark in place of the production server (which is
# stopped for the run and started again after it) and fails unless, after the settling time,
# nothing a viewer would notice has happened: no sound missing, no picture repeated for lack
# of time, no picture decoded late, nothing sent late.
#
# The configurations name their clips as @CLIPS@/NAME.ts: fill that in (sed) when copying one
# to ~/zc-test/scale.
#
# usage (on nixark): gate.sh NAME [SECONDS=240] [SETTLE=120]   (config ~/zc-test/scale/NAME.toml;
#   BIN, AVW and TB_TOKEN as for run.sh)
# TODO: the default of 240 s leaves a window of 100 s, which passed a governor that broke
# three programs every two or three minutes. A run that gates a change is an hour (3600 120);
# make that the default, or refuse a window under ten minutes. And the settling time hides
# the overloaded first minute and a half, the worst a viewer sees (TODO in live.rs, where an
# input is first placed).
set -u
N=$1; S=${2:-240}; SETTLE=${3:-120}; D=$(dirname "$0")
# the control API's token (SPEC 13.1): TB_TOKEN, else the token file the config names, else the
# server's default for this user (it makes the file at its start, before the first snapshot)
token(){ local f; f=$(sed -n 's/^token_file *= *"\(.*\)".*/\1/p' ~/zc-test/scale/"$N".toml | head -1); echo "${TB_TOKEN:-$(cat "${f:-${XDG_CONFIG_HOME:-$HOME/.config}/totalblonder/api-token}")}"; }
snap(){ curl -s -m 2 -H "Authorization: Bearer $(token)" 127.0.0.1:8191/api/metrics > "/tmp/gate_$1"; }
(sleep "$SETTLE"; snap a; sleep $((S - SETTLE - 20)); snap b) &
bash "$D/run.sh" "$N" "$S" > "/tmp/gate_run" 2>&1
wait
sum(){ grep -E "^$2[ {]" "$1" | awk '{s+=$2} END{printf "%d", s+0}'; }
fail=0
printf "%-38s %12s\n" "after ${SETTLE} s, over $((S - SETTLE - 20)) s" "count"
for k in audio_fill_samples_total audio_underruns_total audio_input_blocks_shed_total \
  encoder_shed_total video_ticks_late_total video_ticks_skipped_total decoded_late_pictures_total \
  decoder_behind_packets_total decoder_worker_exits_total late_au_total late_audio_frames_total \
  skipped_datagrams_total source_switches_total; do
  d=$(( $(sum /tmp/gate_b $k) - $(sum /tmp/gate_a $k) ))
  if [ "$d" -ne 0 ]; then fail=1; r=FAIL; else r=ok; fi
  printf "%-38s %12d  %s\n" "$k" "$d" "$r"
done
# (not a failure: the deadline policy's first tool, effort shed where a picture would have
# been given up, SPEC 12.1; of how many ticks)
for k in video_ticks_reduced_total encoder_reduced_total video_ticks_total; do
  printf "%-38s %12d  %s\n" "$k" "$(( $(sum /tmp/gate_b $k) - $(sum /tmp/gate_a $k) ))" "(counted)"
done
echo "inputs: $(grep -E '^decoder_inputs' /tmp/gate_b | sed -E 's/.*place="([a-z_]+)"\} /\1=/' | tr '\n' ' ')"
exit $fail
