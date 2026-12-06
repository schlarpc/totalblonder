// The audio output: a ring of stereo samples fed by the page, played at the context's rate
// once 0.4 s are queued (and again after the ring ran dry).
// It counts the samples it has played (silence while the ring is empty does not count), and
// reports the count with the context's time, so that the page can turn it into the audio
// clock: the PTS of the sample being heard.

"use strict";

class TunerOutput extends AudioWorkletProcessor {
  constructor() {
    super();
    this.size = 48000 * 8;
    this.left = new Float32Array(this.size);
    this.right = new Float32Array(this.size);
    this.read = 0;   // samples played, total
    this.write = 0;  // samples queued, total
    this.underruns = 0;
    // a live stream's audio comes just in time: play only from a cushion of 0.4 s, and
    // build it again after running dry, so that network jitter is not heard
    this.cushion = Math.round(sampleRate * 0.4);
    this.playing = false;
    this.lastReport = 0;
    this.port.onmessage = (e) => {
      const m = e.data;
      if (m.type === "pcm") {
        const pcm = m.pcm;
        const n = pcm.length / 2;
        for (let i = 0; i < n; i++) {
          if (this.write - this.read >= this.size) break; // full: drop the rest
          const k = this.write % this.size;
          this.left[k] = pcm[2 * i];
          this.right[k] = pcm[2 * i + 1];
          this.write++;
        }
      } else if (m.type === "flush") {
        this.read = this.write = 0;
        this.playing = false;
      }
    };
  }

  process(_inputs, outputs) {
    const out = outputs[0];
    const l = out[0], r = out[1] || out[0];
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
    if (currentTime - this.lastReport > 0.02) {
      this.lastReport = currentTime;
      this.port.postMessage({
        type: "clock", played: this.read, queued: this.write - this.read,
        time: currentTime, underruns: this.underruns, playing: this.playing,
      });
    }
    return true;
  }
}

registerProcessor("tuner-output", TunerOutput);
