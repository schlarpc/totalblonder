// The audio output: a ring of stereo samples fed by the page, played at the context's rate.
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
      }
    };
  }

  process(_inputs, outputs) {
    const out = outputs[0];
    const l = out[0], r = out[1] || out[0];
    for (let i = 0; i < l.length; i++) {
      if (this.read < this.write) {
        const k = this.read % this.size;
        l[i] = this.left[k];
        r[i] = this.right[k];
        this.read++;
      } else {
        l[i] = 0;
        r[i] = 0;
        if (i === 0) this.underruns++;
      }
    }
    if (currentTime - this.lastReport > 0.02) {
      this.lastReport = currentTime;
      this.port.postMessage({
        type: "clock", played: this.read, queued: this.write - this.read,
        time: currentTime, underruns: this.underruns,
      });
    }
    return true;
  }
}

registerProcessor("tuner-output", TunerOutput);
