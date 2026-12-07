#!/usr/bin/env bash
# usage: run.sh NAME SECONDS  (config at ~/zc-test/scale/NAME.toml; PROPS: more systemd-run
# arguments, as "-p LoadCredential=eqam:/run/agenix/nixark-eqam" for a config with [modulator];
# TB_TOKEN: the control API's token, else the token file the config names, else the server's
# default for this user, ~/.config/totalblonder/api-token, which it makes at its first start)
set -u; N=$1; S=$2; D=~/zc-test/scale; O=$D/$N; rm -rf $O; mkdir -p $O
token(){ local f; f=$(sed -n 's/^token_file *= *"\(.*\)".*/\1/p' "$D/$N.toml" | head -1); echo "${TB_TOKEN:-$(cat "${f:-${XDG_CONFIG_HOME:-$HOME/.config}/totalblonder/api-token}")}"; }
BIN=${BIN:-$(systemctl cat totalblonder | sed -n 's/^ExecStart=\([^ ]*\)\/bin\/totalblonder.*/\1/p')}; AVW=${AVW:-$(systemctl cat totalblonder | sed -n 's/.*TB_AVWORKER=\([^"]*\)".*/\1/p')}
$BIN/bin/totalblonder --config $D/$N.toml --check || exit 1
sudo systemctl stop totalblonder; trap 'sudo systemctl start totalblonder' EXIT
sudo systemctl reset-failed tb-scale 2>/dev/null
sudo systemd-run -q --unit tb-scale --collect -p User=$USER -p LimitRTPRIO=50 -p LimitMEMLOCK=infinity -p LimitNOFILE=65536 ${PROPS:-} -p StandardOutput=file:$O/log.txt -p StandardError=file:$O/log.txt -E TB_AVWORKER=$AVW $BIN/bin/totalblonder --config $D/$N.toml --duration $S
sleep 2; PID=$(systemctl show tb-scale -p MainPID --value)
sleep $((S-25)); top -b -H -n 1 -d 5 -p $PID | sed -n 8,40p | awk '{print $9, $12}' | sort -rn | head -14 > $O/threads.txt
top -b -n 2 -d 8 | grep -E "tb-avworker|exe" | awk '{s+=$9} END{print "workers cpu% total (2 samples):", s}' >> $O/threads.txt
nvidia-smi --query-gpu=utilization.gpu,utilization.decoder,memory.used,power.draw --format=csv,noheader > $O/gpu.txt
sleep 4; curl -s -H "Authorization: Bearer $(token)" 127.0.0.1:8191/api/metrics > $O/metrics.txt; while systemctl is-active -q tb-scale; do sleep 1; done; echo "done"
m(){ grep -E "^$1" $O/metrics.txt | awk '{s+=$2} END{print s+0}'; }
T=$(m 'video_ticks_total '); U=$(m 'video_tick_microseconds_total ')
echo "ticks $T avg_us $((U/(T>0?T:1))) max_us $(m video_tick_max_microseconds) late $(m 'video_ticks_late_total ') shed $(m encoder_shed_total) repeats $(m encoder_repeats_total) queue_full $(m encoder_queue_full_total)"
echo "ticks skipped $(m "video_ticks_skipped_total ") host pictures waiting $(m video_host_pictures_waiting_total)"; echo "late_au $(m late_au_total) late_audio $(m late_audio_frames_total) skipped_dgrams $(m skipped_datagrams_total) underrun_slots $(m mux_underrun_slots_total) null_dgrams $(m null_datagrams_total) audio_shed $(m audio_input_blocks_shed_total) audio_qfull $(m audio_queue_full_total)"
echo "decoded $(m 'decoded_pictures_total') on_card $(m decoded_card_pictures_total) fallback $(m decode_fallback_pictures_total) worker_exits $(m decoder_worker_exits_total) switches $(m source_switches_total)"
echo "gpu: $(cat $O/gpu.txt)"; echo "threads (cpu% name):"; cat $O/threads.txt | tr '\n' ';'; echo
echo "late ticks after the first 15 s:"; S0=$(head -1 $O/log.txt | cut -c1-19); grep "ended after its deadline" $O/log.txt | awk -v s="$S0" 'BEGIN{split(s,a,/[-T:]/); t0=a[4]*3600+a[5]*60+a[6]} {split(substr($1,1,19),b,/[-T:]/); t=b[4]*3600+b[5]*60+b[6]; if (t-t0>15) print}' | sed -E 's/WARN video: totalblonder::video: //; s/^2026-11-29T//' | cut -c1-100 | head -12
grep -E "ERROR|panicked" $O/log.txt | cut -c1-200 | sort | uniq -c | sort -rn | head -5
grep -E "WARN" $O/log.txt | grep -vE "ended after its deadline|EIT0|hardware decoder|subtitle" | sed -E 's/^[^ ]+ +//; s/input="?[a-z0-9]+"?//g; s/decoder=[a-z0-9]+//; s/[0-9]+/N/g' | cut -c1-140 | sort | uniq -c | sort -rn | head -8
