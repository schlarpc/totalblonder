#!/usr/bin/env bash
# mk.sh I : clip uII.ts, 704x480p29.97 H.264, 20 s: a moving noisy picture (costly to code), the
# index I as six bars across the top (bit 5 first; white = 1) between a white and a black
# reference bar, the index as text, and a tone of 300 + 50 * I Hz.
i=$1; bars=""
x=0; for b in R1 5 4 3 2 1 0 R0; do
  case $b in R1) v=white;; R0) v=black;; *) if [ $(( (i >> b) & 1 )) = 1 ]; then v=white; else v=black; fi;; esac
  bars="$bars,drawbox=x=$x:y=0:w=88:h=96:color=$v:t=fill"; x=$((x+88))
done
ffmpeg -nostdin -v error -y -f lavfi -i "mandelbrot=s=704x480:r=30000/1001:start_scale=$(awk -v i=$i 'BEGIN{print 3-i*0.03}'),noise=alls=28:allf=t+u$bars,drawtext=text='CH $i':fontcolor=yellow:fontsize=140:x=120:y=200:box=1:boxcolor=black" \
  -f lavfi -i "sine=frequency=$((300+50*i)):sample_rate=48000" -t 20.02 -c:v libx264 -preset veryfast -b:v 5M -maxrate 7M -bufsize 7M -g 30 -bf 2 -pix_fmt yuv420p \
  -ac 2 -c:a ac3 -b:a 192k -metadata:s:a:0 language=eng -f mpegts $(printf 'u%02d.ts' $i)
