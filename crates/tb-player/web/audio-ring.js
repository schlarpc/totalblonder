// The audio output's ring and the audio clock's arithmetic, shared by both ways the page
// plays its sound: the AudioWorklet (audio-worklet.js, on the audio thread; a secure context
// only) and the ScriptProcessorNode of a page that is not one (player.js, on the page's
// thread). Both take the same messages ({type: "pcm", pcm}, {type: "flush"}) and make the
// same reports, so the page's clock, A/V offset, buffer and underrun readouts do not depend
// on the path.
//
// The ring: stereo samples fed by the page, played at the context's rate once 0.4 s are
// queued (and again after the ring ran dry: a live stream's audio comes just in time, and
// the cushion keeps network jitter from being heard). It counts the samples it has played
// (silence while the ring is empty does not count); a report gives the count with the
// context time at which the next sample played is heard, which with the PTS of the audio
// gives the audio clock: the PTS of the sample being heard.

export const CUSHION_SECONDS = 0.4;

export class AudioRing {
  // `rate`: the context's sample rate; `size`: the ring's length in samples (8 s at 48 kHz)
  constructor(rate, size = 48000 * 8) {
    this.size = size;
    this.left = new Float32Array(size);
    this.right = new Float32Array(size);
    this.read = 0;   // samples played, total
    this.write = 0;  // samples queued, total
    this.underruns = 0;
    this.cushion = Math.round(rate * CUSHION_SECONDS);
    this.playing = false;
  }

  // a message from the page: interleaved stereo PCM to queue, or a flush
  message(m) {
    if (m.type === "pcm") this.push(m.pcm);
    else if (m.type === "flush") this.flush();
  }

  // interleaved stereo samples into the ring; past a full ring the rest is dropped
  push(pcm) {
    const n = pcm.length / 2;
    for (let i = 0; i < n; i++) {
      if (this.write - this.read >= this.size) break; // full: drop the rest
      const k = this.write % this.size;
      this.left[k] = pcm[2 * i];
      this.right[k] = pcm[2 * i + 1];
      this.write++;
    }
  }

  flush() {
    this.read = this.write = 0;
    this.playing = false;
  }

  // the samples queued and not played
  get queued() {
    return this.write - this.read;
  }

  // the next l.length samples into l and r (r may be l): the ring's, else silence; running
  // dry while playing is an underrun, and playing starts again from the cushion
  render(l, r) {
    if (!this.playing && this.write - this.read >= this.cushion) this.playing = true;
    for (let i = 0; i < l.length; i++) {
      if (this.playing && this.read < this.write) {
        const k = this.read % this.size;
        l[i] = this.left[k];
        r[i] = this.right[k];
        this.read++;
      } else {
        l[i] = 0;
        r[i] = 0;
        if (this.playing) {
          this.underruns++;
          this.playing = false;
        }
      }
    }
  }

  // the report the page's clock is made from: `played` samples were heard by context time
  // `time`; `ahead`, how far past the context's own time `time` may be when the page reads it
  // (0 for the worklet, which reports at the quantum it renders, counting that quantum: a
  // quantum, 2.7 ms, early; the script node renders a buffer before it is heard and reports
  // the samples before that buffer with the time it starts to be heard)
  report(time, played = this.read, ahead = 0) {
    return {
      type: "clock", played, queued: this.write - this.read, time,
      underruns: this.underruns, playing: this.playing, ahead,
    };
  }
}

// The samples of the anchor's track heard by context time `now`: the report's count, less
// the anchor's sample, plus what played since the report (only while playing), less the
// output's latency (`latency` seconds). The time since the report is not taken below
// −report.ahead.
export function heardSamples(report, anchorSample, rate, now, latency) {
  const since = report.playing ? Math.max(-(report.ahead ?? 0), now - report.time) : 0;
  return report.played - anchorSample + (since - latency) * rate;
}
