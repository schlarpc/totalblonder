// The player's audio ring and clock arithmetic (web/audio-ring.js), shared by the AudioWorklet
// and the ScriptProcessorNode of a page that is not a secure context. Run: node --test
// crates/tb-player/web-tests (the flake's check `player-js`).

import test from "node:test";
import assert from "node:assert/strict";
import { AudioRing, CUSHION_SECONDS, heardSamples } from "../web/audio-ring.js";

const RATE = 48000;
const CUSHION = RATE * CUSHION_SECONDS;

// interleaved stereo: left k, right −k, counting from `from`
function pcm(n, from = 1) {
  const a = new Float32Array(2 * n);
  for (let i = 0; i < n; i++) {
    a[2 * i] = from + i;
    a[2 * i + 1] = -(from + i);
  }
  return a;
}

const near = (got, want) => assert.ok(Math.abs(got - want) < 1e-6, `${got} is not ${want}`);

function render(ring, n) {
  const l = new Float32Array(n), r = new Float32Array(n);
  ring.render(l, r);
  return { l, r };
}

test("nothing plays until the cushion of 0.4 s is queued, then the ring plays in order", () => {
  const ring = new AudioRing(RATE);
  ring.push(pcm(CUSHION - 1));
  let { l } = render(ring, 128);
  assert.ok(l.every((x) => x === 0));
  assert.equal(ring.read, 0);
  assert.equal(ring.playing, false);
  ring.push(pcm(1, CUSHION));
  const out = render(ring, 128);
  assert.equal(ring.playing, true);
  assert.equal(ring.read, 128);
  assert.deepEqual([...out.l.slice(0, 3)], [1, 2, 3]);
  assert.deepEqual([...out.r.slice(0, 3)], [-1, -2, -3]);
  assert.equal(ring.queued, CUSHION - 128);
});

test("running dry while playing is one underrun, and playing starts again from the cushion", () => {
  const ring = new AudioRing(RATE);
  ring.push(pcm(CUSHION));
  render(ring, CUSHION - 10);
  const { l } = render(ring, 128);
  assert.equal(l[9], CUSHION);
  assert.ok(l.slice(10).every((x) => x === 0));
  assert.equal(ring.underruns, 1);
  assert.equal(ring.playing, false);
  assert.equal(ring.read, CUSHION); // silence is not counted
  render(ring, 4096);
  assert.equal(ring.underruns, 1); // not again while it waits
  ring.push(pcm(CUSHION - 1));
  render(ring, 128);
  assert.equal(ring.read, CUSHION);
  ring.push(pcm(1));
  render(ring, 128);
  assert.equal(ring.read, CUSHION + 128);
});

test("a full ring drops the rest; a flush empties it and stops it", () => {
  const ring = new AudioRing(RATE, 1000);
  ring.push(pcm(1500));
  assert.equal(ring.queued, 1000);
  ring.message({ type: "flush" });
  assert.equal(ring.queued, 0);
  assert.equal(ring.read, 0);
  assert.equal(ring.playing, false);
  ring.message({ type: "pcm", pcm: pcm(10) });
  assert.equal(ring.queued, 10);
});

test("one channel out: left and right may be the same array", () => {
  const ring = new AudioRing(RATE);
  ring.push(pcm(CUSHION));
  const l = new Float32Array(4);
  ring.render(l, l);
  assert.deepEqual([...l], [-1, -2, -3, -4]); // the right channel written last
});

test("the report: samples played, queued, underruns, the time and how far ahead", () => {
  const ring = new AudioRing(RATE);
  ring.push(pcm(CUSHION + 100));
  render(ring, 128);
  assert.deepEqual(ring.report(1.5), {
    type: "clock", played: 128, queued: CUSHION - 28, time: 1.5, underruns: 0, playing: true, ahead: 0,
  });
  assert.equal(ring.report(2, 0, 0.17).played, 0);
  assert.equal(ring.report(2, 0, 0.17).ahead, 0.17);
});

test("heard: the report's count, advanced with the context's time while playing, less the latency", () => {
  const p = { played: 48000, time: 10, playing: true, ahead: 0 };
  near(heardSamples(p, 1000, RATE, 10.5, 0), 47000 + 24000);
  near(heardSamples(p, 1000, RATE, 10.5, 0.1), 47000 + 19200);
  // not playing: the count as it is
  near(heardSamples({ ...p, playing: false }, 1000, RATE, 10.5, 0), 47000);
  // the worklet's report is never ahead of the context's time: a report read early counts 0
  near(heardSamples(p, 0, RATE, 9.9, 0), 48000);
  // the script node's may be, by as much as it says
  const s = { ...p, ahead: 0.2 };
  near(heardSamples(s, 0, RATE, 9.9, 0), 48000 - 4800);
  near(heardSamples(s, 0, RATE, 9.5, 0), 48000 - 9600);
});

// The script node's way: a buffer of N filled before it is heard, reported as the samples
// before it with the time it starts to be heard. Read at any time while it plays steadily,
// the clock is the samples whose time has come, as the worklet's is.
test("heard through the script node's reports is the samples whose time has come", () => {
  const N = 4096;
  const ring = new AudioRing(RATE);
  ring.push(pcm(RATE * 4));
  const ahead = (2 * N) / RATE;
  // buffer k is heard from t0 + k N / RATE; the page fills it a buffer early
  const t0 = 3;
  let report = null;
  for (let k = 0; k < 20; k++) {
    const playbackTime = t0 + (k * N) / RATE;
    const before = ring.read;
    render(ring, N);
    report = ring.report(playbackTime, before, ahead);
    // the page reads the clock while buffer k−1 is heard, before buffer k starts
    for (const f of [0, 0.25, 0.5, 0.99]) {
      const now = playbackTime - ((1 - f) * N) / RATE;
      const want = (now - t0) * RATE;
      assert.ok(Math.abs(heardSamples(report, 0, RATE, now, 0) - want) < 1e-6, `k=${k} f=${f}`);
    }
  }
});

// The ring was the worklet's own code; it moved into AudioRing unchanged. The worklet's
// body before the move (f18a5b60, audio-worklet.js), run against AudioRing on random
// messages and render sizes: every sample out and the whole state agree.
class Before {
  constructor(sampleRate) {
    this.size = 48000 * 8;
    this.left = new Float32Array(this.size);
    this.right = new Float32Array(this.size);
    this.read = 0;
    this.write = 0;
    this.underruns = 0;
    this.cushion = Math.round(sampleRate * 0.4);
    this.playing = false;
  }
  onmessage(m) {
    if (m.type === "pcm") {
      const pcm = m.pcm;
      const n = pcm.length / 2;
      for (let i = 0; i < n; i++) {
        if (this.write - this.read >= this.size) break;
        const k = this.write % this.size;
        this.left[k] = pcm[2 * i];
        this.right[k] = pcm[2 * i + 1];
        this.write++;
      }
    } else if (m.type === "flush") {
      this.read = this.write = 0;
      this.playing = false;
    }
  }
  process(l, r) {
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
}

test("AudioRing behaves as the worklet's ring did, on random inputs", () => {
  let seed = 12345;
  const rand = (n) => {
    seed = (seed * 1103515245 + 12345) >>> 0;
    return seed % n;
  };
  for (const rate of [48000, 44100, 32000]) {
    const a = new Before(rate), b = new AudioRing(rate);
    let next = 1;
    for (let step = 0; step < 4000; step++) {
      const what = rand(100);
      if (what < 45) {
        const p = pcm(rand(6000), next);
        next += p.length / 2;
        a.onmessage({ type: "pcm", pcm: p });
        b.message({ type: "pcm", pcm: p });
      } else if (what < 47) {
        a.onmessage({ type: "flush" });
        b.message({ type: "flush" });
      } else {
        const n = [128, 256, 4096, 8192][rand(4)];
        const la = new Float32Array(n), ra = new Float32Array(n);
        const lb = new Float32Array(n), rb = new Float32Array(n);
        a.process(la, ra);
        b.render(lb, rb);
        assert.deepEqual(lb, la);
        assert.deepEqual(rb, ra);
      }
      for (const k of ["read", "write", "underruns", "cushion", "playing", "size"]) assert.equal(b[k], a[k], k);
    }
    assert.deepEqual(b.left, a.left);
    assert.deepEqual(b.right, a.right);
  }
});
