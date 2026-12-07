// The audio output in a secure context: the ring (audio-ring.js) on the audio thread, fed by
// the page through the port, played a render quantum at a time; every 20 ms it reports the
// samples played with the context's time, from which the page makes the audio clock.
// (A page that is not a secure context has no audio worklet; player.js plays the same ring
// through a ScriptProcessorNode there.)

import { AudioRing } from "./audio-ring.js";

class TunerOutput extends AudioWorkletProcessor {
  constructor() {
    super();
    this.ring = new AudioRing(sampleRate);
    this.lastReport = 0;
    this.port.onmessage = (e) => this.ring.message(e.data);
  }

  process(_inputs, outputs) {
    const out = outputs[0];
    this.ring.render(out[0], out[1] || out[0]);
    if (currentTime - this.lastReport > 0.02) {
      this.lastReport = currentTime;
      this.port.postMessage(this.ring.report(currentTime));
    }
    return true;
  }
}

registerProcessor("tuner-output", TunerOutput);
