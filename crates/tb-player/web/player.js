// The virtual tuner's page: the lineup from the server, one channel at a time decoded in a
// worker (tb_player.wasm) and presented here. Audio is the master clock: an AudioWorklet
// plays the PCM and counts the samples it has played, which with the PTS of the audio gives
// the time being heard; each video frame is shown while that time is within its display
// period (fields at field rate for interlaced frames: a bob deinterlacer driven by
// top_field_first and repeat_first_field). With no audio the clock is the page's own,
// started at the first frame. A jump of the timestamps (a discontinuity) re-anchors both.
// Audio that the browser does not let play yet (no click on the page: its autoplay rule)
// is dropped, not queued, and the page's clock runs until it plays.
//
// Embedded (`?embed`, in a frame of the operator's web UI, same origin, SPEC §13.8): the page
// is the picture alone; it plays `?stream=` at once, posts its readouts to the window that
// embeds it, and takes {type: "watch", url} and {type: "stop"} from it. Both ways only with
// a window of its own origin.

import { Renderer } from "./render.js";

const TICKS = 90000;
const $ = (id) => document.getElementById(id);

class Player {
  constructor(canvas, capture) {
    this.renderer = new Renderer(canvas, capture);
    this.ticks = 0;
    this.worker = null;
    this.audio = null;      // {ctx, node}
    this.frames = [];       // decoded, in display order, waiting
    this.reset();
    this.stats = {};
    this.dropped = 0;
    this.shown = 0;
    this.lastRate = 30000 / 1001;
    this.url = null;
    requestAnimationFrame((t) => this.tick(t));
  }

  reset() {
    for (const f of this.frames ?? []) release(f);
    this.frames = [];
    this.received = 0;      // frames got from this worker
    this.uploadMs = 0;      // time in the renderer's upload, summed, and the frames
    this.uploads = 0;
    this.anchor = null;     // {pts, sample}: the audio sample `sample` has PTS `pts`
    this.queued = 0;        // audio samples sent to the worklet
    this.played = null;     // {played, ctxTime}
    this.videoClock = null; // {pts, wall}: without audio
    this.smoothed = null;   // {t, wall}: the audio clock as frames are timed (smooth())
    this.lastAudioWall = 0;
    this.nextPts = null;
    this.current = null;
    this.dropped = 0;
    this.shown = 0;
    this.reanchors = 0;
    this.offsets = [];      // clock − PTS as each new frame was first shown (ms), the last 120
    this.firstFrameMs = null;
    this.startedAt = performance.now();
    this.ended = null;      // why the stream stopped, if it did
  }

  async start(url, program) {
    this.stop();
    this.reset();
    this.url = url;
    if (!this.audio) {
      const ctx = new AudioContext({ sampleRate: 48000, latencyHint: "playback" });
      await ctx.audioWorklet.addModule("audio-worklet.js");
      const node = new AudioWorkletNode(ctx, "tuner-output", { outputChannelCount: [2] });
      node.connect(ctx.destination);
      node.port.onmessage = (e) => {
        if (e.data.type === "clock") {
          this.played = { played: e.data.played, ctxTime: e.data.time, queued: e.data.queued, underruns: e.data.underruns, playing: e.data.playing };
        }
      };
      this.audio = { ctx, node };
      // (audio starts once the browser lets it: from here, with a clock of its own)
      ctx.addEventListener("statechange", () => {
        if (ctx.state === "running") this.restartAudio();
      });
    }
    // (not awaited: without a click on the page the browser may hold it until there is one)
    this.audio.ctx.resume().catch(() => {});
    this.restartAudio();
    this.worker = new Worker("worker.js");
    this.worker.onmessage = (e) => this.message(e.data);
    this.worker.postMessage({ type: "start", url, program: program || 0 });
  }

  // the audio from now on: nothing queued, the clock anchored at the next PTS
  restartAudio() {
    this.audio.node.port.postMessage({ type: "flush" });
    this.anchor = null;
    this.queued = 0;
    this.played = null;
    this.smoothed = null;
  }

  // whether the browser plays audio now
  get sounding() {
    return !!this.audio && this.audio.ctx.state === "running";
  }

  stop() {
    if (this.worker) {
      this.worker.postMessage({ type: "stop" });
      this.worker.terminate();
      this.worker = null;
    }
  }

  message(m) {
    switch (m.type) {
      case "frame":
        this.frame(m);
        break;
      case "audio":
        this.pcm(m);
        break;
      case "stats":
        // (a failure is said on the page, and goes when the video comes back)
        if ((m.failure ?? null) !== (this.stats.failure ?? null)) status(m.failure ?? "");
        this.stats = m;
        break;
      case "error":
        this.ended = m.message;
        status(m.message);
        break;
      case "end":
        this.ended = "The stream ended.";
        status(this.ended);
        break;
    }
  }

  // what the page holds, for the worker's pace (H.264: decoded frames hold the decoder's
  // buffers until they are shown)
  level() {
    this.worker?.postMessage({ type: "level", frames: this.frames.length, received: this.received });
  }

  // display duration of a frame in 90 kHz ticks (H.262 6.3.10: repeat_first_field)
  duration(f) {
    const period = TICKS / f.rate;
    if (!f.rff) return period;
    if (f.progressiveSequence) return period * (f.tff ? 3 : 2);
    return period * 1.5;
  }

  frame(f) {
    if (this.firstFrameMs === null) {
      this.firstFrameMs = performance.now() - this.startedAt;
      status("");
    }
    this.lastRate = f.rate;
    if (f.pts < 0) f.pts = this.nextPts ?? 0;
    f.duration = this.duration(f);
    this.nextPts = f.pts + f.duration;
    this.frames.push(f);
    this.received++;
    this.level();
    // a player that cannot keep up keeps the newest
    while (this.frames.length > 90) {
      release(this.frames.shift());
      this.dropped++;
    }
  }

  pcm(m) {
    // (audio the browser does not play yet is dropped; the clock is the page's meanwhile)
    if (!this.sounding) return;
    const n = m.pcm.length / 2;
    if (m.pts >= 0) {
      if (this.anchor) {
        const expected = this.anchor.pts + ((this.queued - this.anchor.sample) * TICKS) / m.rate;
        const gap = m.pts - expected;
        if (gap > 0.05 * TICKS && gap < 2 * TICKS) {
          // audio missing: fill with silence to keep the clock
          const fill = Math.round((gap * m.rate) / TICKS);
          this.audio.node.port.postMessage({ type: "pcm", pcm: new Float32Array(fill * 2) });
          this.queued += fill;
        } else if (Math.abs(gap) >= 2 * TICKS) {
          // a discontinuity: start the clock again from here
          this.anchor = null;
          this.reanchors++;
          this.audio.node.port.postMessage({ type: "flush" });
          this.queued = 0;
          this.played = null;
        }
      }
      if (!this.anchor) this.anchor = { pts: m.pts, sample: this.queued, rate: m.rate };
    }
    this.audio.node.port.postMessage({ type: "pcm", pcm: m.pcm }, [m.pcm.buffer]);
    this.queued += n;
    this.lastAudioWall = performance.now();
  }

  // the PTS being presented now, or null before anything can be shown
  clock(now) {
    const a = this.anchor, p = this.played;
    const audioAlive = a && p && performance.now() - this.lastAudioWall < 1500;
    if (audioAlive && p.played > a.sample) {
      const ctx = this.audio.ctx;
      const latency = (ctx.outputLatency || 0) + (ctx.baseLatency || 0);
      const since = p.playing ? Math.max(0, ctx.currentTime - p.ctxTime) : 0;
      const heard = p.played - a.sample + (since - latency) * a.rate;
      this.videoClock = null;
      return this.smooth(a.pts + (heard * TICKS) / a.rate, now);
    }
    if (audioAlive) return null; // audio is starting: wait for it
    if (!this.frames.length && !this.current) return null;
    if (!this.videoClock) {
      const f = this.frames[0] || this.current;
      this.videoClock = { pts: f.pts, wall: now };
    }
    return this.videoClock.pts + ((now - this.videoClock.wall) * TICKS) / 1000;
  }

  // The audio clock as the frames are timed by: it runs with the page's time and is pulled
  // a twentieth of the way toward the audio's position at each animation frame, so a step in
  // that position (a report of the worklet arriving late, outputLatency changing) does not
  // move it a whole frame at once. Measured in Chrome 157 at 138 animation frames a second:
  // the raw clock skipped about one 1080i frame in twenty. A difference of 100 ms or more is
  // taken at once (a start, a re-anchor).
  smooth(raw, now) {
    const s = this.smoothed;
    if (s) {
      const predicted = s.t + ((now - s.wall) * TICKS) / 1000;
      if (Math.abs(raw - predicted) < 0.1 * TICKS) {
        const t = Math.max(s.t, predicted + (raw - predicted) * 0.05);
        this.smoothed = { t, wall: now };
        return t;
      }
    }
    this.smoothed = { t: raw, wall: now };
    return raw;
  }

  tick(now) {
    requestAnimationFrame((t) => this.tick(t));
    this.ticks++;
    const t = this.clock(now);
    if (t !== null) this.present(t);
    this.showStats();
  }

  present(t) {
    // a timestamp jump of the video against the clock: re-anchor
    const head = this.frames[0];
    if (head && Math.abs(head.pts - t) > 5 * TICKS && (!this.current || Math.abs(this.current.pts - t) > 5 * TICKS)) {
      this.videoClock = { pts: head.pts, wall: performance.now() };
      if (!this.anchor || performance.now() - this.lastAudioWall > 1500) t = head.pts;
      else {
        // the audio's clock rules; frames far from it are from before a jump
        while (this.frames.length && this.frames[0].pts + this.frames[0].duration < t - 5 * TICKS) {
          release(this.frames.shift());
          this.dropped++;
        }
      }
      this.reanchors++;
    }
    // frames whose time has passed are dropped, keeping the latest that has started
    let pick = null;
    while (this.frames.length && this.frames[0].pts <= t) {
      if (pick) {
        release(pick);
        this.dropped++;
      }
      pick = this.frames.shift();
    }
    if (pick) {
      this.level();
      if (this.current && pick !== this.current) this.shown++;
      this.offsets.push(((t - pick.pts) * 1000) / TICKS);
      if (this.offsets.length > 120) this.offsets.shift();
      this.current = pick;
      const t0 = performance.now();
      this.renderer.upload(pick);
      this.uploadMs += performance.now() - t0;
      this.uploads++;
      // (the texture has it now: a decoder's frame goes back to it)
      release(pick);
    }
    const f = this.current;
    if (!f) return;
    let field = 0;
    if (!f.progressiveFrame) {
      // bob: the fields in their order, each for a field period; a repeated first field
      // comes back third
      const fieldTicks = TICKS / f.rate / 2;
      const k = Math.max(0, Math.floor((t - f.pts) / fieldTicks));
      const order = f.tff ? [1, 2, 1] : [2, 1, 2];
      field = order[Math.min(k, f.rff ? 2 : 1)];
    }
    this.renderer.draw(field);
  }

  // the readouts, as numbers and words (the embedding window lays them out)
  readouts() {
    const s = this.stats;
    const p = this.played || {};
    const rate = this.anchor ? this.anchor.rate : 48000;
    const f = this.current;
    const o = this.offsets;
    const mean = o.length ? o.reduce((a, b) => a + b, 0) / o.length : null;
    return {
      url: this.url,
      video: s.video ?? null,
      width: f ? f.width : null,
      height: f ? f.height : null,
      interlaced: f ? !f.progressiveSequence : null,
      rate: f ? f.rate : null,
      shown: this.shown,
      dropped: this.dropped,
      // the video against the clock it is shown by: the audio's, where it plays
      avOffsetMs: mean,
      clock: this.anchor && this.played ? "audio" : f ? "page" : null,
      sound: this.sounding,
      audioBufferMs: p.queued !== undefined ? (p.queued / rate) * 1000 : null,
      underruns: p.underruns ?? 0,
      ccErrors: s.ccErrors ?? 0,
      transportErrors: s.transportErrors ?? 0,
      concealed: s.concealed ?? 0,
      decodeMsPerFrame: s.decodeMsPerFrame || null,
      decoderLatencyMs: s.decoderLatencyMs ?? null,
      firstFrameMs: this.firstFrameMs,
      bytes: s.bytes ?? 0,
      failure: s.failure ?? null,
      uploadMsPerFrame: this.uploads ? this.uploadMs / this.uploads : null,
      ended: this.ended,
      ticks: this.ticks,
    };
  }

  showStats() {
    if (embedded) return;
    const s = this.stats;
    const p = this.played || {};
    const rate = this.anchor ? this.anchor.rate : 48000;
    const r = this.readouts();
    const rows = [
      ["video", s.video ?? "–"],
      ["A/V offset", r.avOffsetMs === null ? "–" : `${r.avOffsetMs.toFixed(1)} ms (${r.clock} clock)`],
      ["decode", s.decodeMsPerFrame ? `${s.decodeMsPerFrame.toFixed(2)} ms/frame` : "–"],
      ["upload", r.uploadMsPerFrame ? `${r.uploadMsPerFrame.toFixed(2)} ms/frame` : "–"],
      ["decoder latency", s.decoderLatencyMs ? `${s.decoderLatencyMs.toFixed(1)} ms` : "–"],
      ["frames shown", this.shown],
      ["frames dropped", this.dropped],
      ["video buffer", `${this.frames.length} frames`],
      ["audio buffer", p.queued !== undefined ? `${((p.queued / rate) * 1000).toFixed(0)} ms` : "–"],
      ["audio underruns", p.underruns ?? 0],
      ["continuity errors", s.ccErrors ?? 0],
      ["transport errors", s.transportErrors ?? 0],
      ["concealed macroblocks", s.concealed ?? 0],
      ["video syntax errors", s.videoErrors ?? 0],
      ["audio frames concealed", s.audioConcealed ?? 0],
      ["re-anchors", this.reanchors],
      ["received", s.bytes ? `${(s.bytes / 1e6).toFixed(1)} MB` : "–"],
    ];
    const f = this.current;
    if (f) rows.unshift(["picture", `${f.width}x${f.height} ${f.progressiveSequence ? "p" : "i"} ${f.rate.toFixed(2)} Hz`]);
    $("stats").innerHTML = rows.map(([k, v]) => `<tr><th>${k}</th><td>${v}</td></tr>`).join("");
  }
}

// a decoder's frame (H.264) is closed once it is uploaded or dropped; plain planes need nothing
function release(f) {
  if (f?.video) {
    f.video.close();
    f.video = null;
  }
}

function status(text) {
  const el = $("status");
  el.textContent = text;
  el.hidden = !text;
}

async function lineup(player) {
  const list = $("channels");
  let channels = [];
  try {
    const r = await fetch("/api/channels", { cache: "no-store" });
    channels = await r.json();
  } catch (e) {
    status(`no lineup: ${e}`);
  }
  list.innerHTML = "";
  for (const c of channels) {
    const b = document.createElement("button");
    b.textContent = `${c.channel ?? `${c.carrier}/${c.program}`} ${c.name ?? ""}`;
    b.onclick = () => {
      status(`tuning ${b.textContent}`);
      player.start(c.url);
      for (const x of list.children) x.classList.toggle("on", x === b);
    };
    list.appendChild(b);
  }
}

const q = new URLSearchParams(location.search);
const embedded = q.has("embed");
document.body.classList.toggle("embed", embedded);
const player = new Player($("screen"), q.has("capture"));
window.tunerPlayer = player;
if (embedded) {
  // the window that embeds this page, of the same origin: its readouts go there, its orders
  // come from there
  const parentOrigin = location.origin;
  const sound = $("sound");
  const showSound = () => {
    sound.hidden = player.sounding || !player.url;
  };
  sound.addEventListener("click", () => player.audio?.ctx.resume().then(showSound, showSound));
  const watch = (url) => {
    if (typeof url !== "string" || !url.startsWith("/stream/")) return;
    status("Tuning…");
    player.start(url).then(showSound, (e) => status(String(e)));
  };
  addEventListener("message", (e) => {
    if (e.origin !== parentOrigin || e.source !== parent) return;
    if (e.data?.type === "watch") watch(e.data.url);
    if (e.data?.type === "stop") {
      player.stop();
      player.url = null;
    }
  });
  if (q.get("stream")) watch(q.get("stream"));
  setInterval(() => {
    showSound();
    if (parent !== window) parent.postMessage({ type: "tuner-readouts", ...player.readouts() }, parentOrigin);
  }, 500);
} else {
  if (q.get("stream")) {
    status(`click to play ${q.get("stream")}`);
    document.body.addEventListener("click", () => player.start(q.get("stream"), Number(q.get("program") || 0)), { once: true });
  }
  lineup(player);
}
