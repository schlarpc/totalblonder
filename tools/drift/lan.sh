#!/usr/bin/env bash
# The four producers here, a server on another machine (HOST, reached with ssh as REMOTE),
# over the network between them: lan.sh MODE(follow|lock) PPM SECONDS TAG
#   env BIN, AVW: the server and worker on the remote machine; HOST ($HOST), REMOTE
#   (nixark), DIR there with follow.toml and lock.toml (~/zc-test/net: four programs fed by
#   inputs rtmp, srt, udp and hls on HOST's ports 19350, 9100, 5600, and this machine's
#   port 8780 for HLS). Both machines' firewalls must let those through. For jitter and
#   loss, on this machine's interface to HOST:
#     tc qdisc add dev IF root handle 1: prio bands 4
#     tc qdisc add dev IF parent 1:4 handle 40: netem slot 2ms 30ms loss 1%
#     tc filter add dev IF parent 1: protocol ip u32 match ip dst HOST/32 match ip dport PORT 0xffff flowid 1:4
#   (and sport 8780 for HLS; "slot" delays in bursts without reordering).
set -u; MODE=$1; PPM=$2; S=$3; TAG=$4; D=$(cd "$(dirname "$0")"; pwd); O=$D/lan_$TAG; rm -rf $O; mkdir -p $O
: "${BIN:?the server on the remote machine}" "${AVW:?the worker on the remote machine}"
HOST=${HOST:-$HOST}; REMOTE=${REMOTE:-nixark}; DIR=${DIR:-zc-test/net}
(cd $D/hls && BIND=0.0.0.0 python3 publish.py $PPM $((S+30)) 8780 > $O/hls.log 2>&1) &
sleep 12
ssh $REMOTE "cd $DIR && rm -f out_$MODE.ts && TB_AVWORKER=$AVW nohup $BIN --config $MODE.toml --duration $((S+10)) > server_$MODE.log 2>&1 &"
sleep 4
(cd $D/rtmp && python3 rtmppub.py $HOST 19350 live sync $PPM $S > $O/rtmp.log 2>&1) &
(cd $D/srt && DEST=srt://$HOST:9100 ./produce.sh $PPM $S > $O/srt.log 2>&1) &
(cd $D/ts_udp && LOOP=gap DEST=$HOST:5600 ./produce.sh $PPM $S > $O/udp.log 2>&1) &
sleep $((S+14)); kill $(jobs -p) 2>/dev/null; wait 2>/dev/null
ssh $REMOTE "cd $DIR && grep -E 'session ended|source.switch|live input moved|behind its clock|source.dropped' server_$MODE.log | cut -c12-19,28-150" > $O/events.txt
scp -q $REMOTE:$DIR/out_$MODE.ts $O/out.ts
echo "== $TAG: mode=$MODE ppm=$PPM (sound minus picture ms, median per 20 s window)"
i=0; for k in rtmp srt udp hls; do i=$((i+1))
  ffmpeg -nostdin -v error -y -i $O/out.ts -map 0:p:$i -c copy -f mpegts $O/p.ts 2>/dev/null
  line=""; lo=999; hi=-999
  for t in $(seq 15 20 $((S-25))); do
    ffmpeg -nostdin -v error -y -ss $t -t 20 -i $O/p.ts -c copy -f mpegts $O/w.ts 2>/dev/null
    r=$(python3 $D/../rfprobe/sync.py $O/w.ts 2>/dev/null | sed -n 's/.*audio minus.*ms: min \(-\?[0-9]*\) median \(-\?[0-9]*\) max \(-\?[0-9]*\).*/\2 \1 \3/p')
    set -- ${r:-x x x}; line="$line $1"
    [ "$1" != x ] && { [ $2 -lt $lo ] && lo=$2; [ $3 -gt $hi ] && hi=$3; }
  done
  printf "  %-5s%s   (range %s..%s)\n" $k "$line" $lo $hi
done
echo "  events: $(grep -c . $O/events.txt) ($(grep -c 'to=slate' $O/events.txt) to slate, $(grep -c 'session ended' $O/events.txt) hls restarts, $(grep -c 'source.dropped' $O/events.txt) drops)"
rm -f $O/out.ts $O/p.ts $O/w.ts
