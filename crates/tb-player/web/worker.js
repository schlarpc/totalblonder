// The decoding worker: fetches the program's transport stream (a streamed HTTP response),
// hands it to the WebAssembly core (tb_player.wasm: demultiplexer, MPEG-2 video and AC-3
// decoders) and posts decoded frames and audio to the page, with the transfer of their
// buffers (no copy on the way).
//
// H.264 video (stream_type 0x1B) is decoded by the browser (WebCodecs VideoDecoder, the
// hardware decoder where the browser has one): the core hands over its access units with
// their times and the decoder's configuration record; each decoded VideoFrame is copied
// into memory (I420 or NV12, as the decoder gives it), closed at once, and posted as an
// MPEG-2 frame is, so the page shows both the same way. Frames in the page are its own
// buffers, so the decoder's frame pool is never held by a page that waits.
//
// Messages in:  {type: "start", url, program, bench, copy}   {type: "stop"}
// Messages out: {type: "frame", ...}  {type: "audio", ...}  {type: "stats", ...}
//               {type: "error", message}  {type: "end"}  {type: "bench", ...}

"use strict";

let wasm = null;
let mem = null;
let abort = null;
let decodeMs = 0;       // time spent in tb_push since the last stats
let decodedFrames = 0;  // frames taken since the last stats
let totalDecodeMs = 0;
let totalFrames = 0;
let bytes = 0;
let level = 0;          // frames waiting in the page, as it last said

// H.264 through the browser's decoder
let vdec = null;        // the VideoDecoder
let vdecConfig = -1;    // the configuration number it was configured with
let waitKey = true;     // nothing until a key access unit
let seq = 0;            // timestamps given to the decoder: a sequence number, see `meta`
const meta = new Map(); // seq → the access unit's description (and when it went in)
let copying = Promise.resolve(); // frames are copied out in their output order
let unitsSkipped = 0;   // access units dropped before a key one (a start, an error)
let decoderErrors = 0;
let latencyMs = 0;      // decode() to output, summed since the last stats
let codecName = null;
let failure = null;     // the decoder's last error, as the browser said it

async function load() {
  if (wasm) return;
  const { instance } = await WebAssembly.instantiateStreaming(fetch("tb_player.wasm"), {});
  wasm = instance.exports;
  mem = wasm.memory;
}

function f64(addr, n) {
  return new Float64Array(mem.buffer, addr, n);
}

const FI = {
  width: 0, height: 1, stride: 2, cstride: 3, chroma: 4, pts: 5, tff: 6, rff: 7,
  progressiveFrame: 8, progressiveSequence: 9, rateNum: 10, rateDen: 11, matrix: 12,
  concealed: 13, pictureType: 14, aspect: 16, codedHeight: 17, chromaHeight: 18,
};
const ST = [
  "packets", "ccErrors", "pesDropped", "pictures", "picturesSkipped", "videoErrors",
  "concealed", "audioFrames", "audioConcealed", "audioSkipped", "videoQueued", "transportErrors",
  "unitsDropped",
];
// an H.264 access unit's description (tb_au_info, crates/tb-player/src/h264.rs AuInfo)
const AU = {
  pts: 0, key: 1, tff: 2, rff: 3, progressiveFrame: 4, progressiveSequence: 5, rateNum: 6,
  rateDen: 7, width: 8, height: 9, config: 10, matrix: 11, fieldPair: 12,
};
const VIDEO = ["", "MPEG-2", "H.264"];

const hex = (b) => b.toString(16).padStart(2, "0");

// a new decoder for configuration `n`, or the one there configured again
function configure(n) {
  const len = wasm.tb_au_config_len();
  if (!len) return false;
  const description = new Uint8Array(mem.buffer, wasm.tb_au_config(), len).slice();
  // RFC 6381 §3.3: avc1.PPCCLL from the record's profile, compatibility and level
  const codec = `avc1.${hex(description[1])}${hex(description[2])}${hex(description[3])}`;
  if (!vdec || vdec.state === "closed") {
    vdec = new VideoDecoder({
      output: (frame) => output(frame),
      error: (e) => {
        // the decoder is closed: a new one at the next key access unit
        decoderErrors++;
        failure = `${codec}: ${e.message}`;
        vdec = null;
        vdecConfig = -1;
        waitKey = true;
        meta.clear();
      },
    });
  }
  vdec.configure({ codec, description, hardwareAcceleration: "no-preference", optimizeForLatency: true });
  vdecConfig = n;
  codecName = codec;
  return true;
}

// the next H.264 access units into the decoder
function decodeUnits(post) {
  let n;
  while ((n = wasm.tb_au_next())) {
    const info = f64(wasm.tb_au_info(), 16).slice();
    const key = info[AU.key] > 0;
    if (!vdec || vdec.state === "closed" || info[AU.config] !== vdecConfig) {
      // (a decoder starts, or takes new parameter sets, at a key access unit)
      if (!key || !configure(info[AU.config])) {
        unitsSkipped++;
        continue;
      }
      waitKey = false;
    }
    if (waitKey && !key) {
      unitsSkipped++;
      continue;
    }
    waitKey = false;
    const data = new Uint8Array(mem.buffer, wasm.tb_au_ptr(), n).slice();
    const ts = seq++;
    meta.set(ts, { info, at: performance.now(), post });
    vdec.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: ts, data }));
  }
}

// a decoded frame: copied out, closed, posted as an MPEG-2 frame is
function output(frame) {
  const m = meta.get(frame.timestamp);
  meta.delete(frame.timestamp);
  copying = copying.then(() => copyOut(frame, m)).catch((e) => {
    failure = String(e);
  });
}

async function copyOut(frame, m) {
  try {
    if (!m) return; // (from before an error or a stop)
    decodedFrames++;
    totalFrames++;
    latencyMs += performance.now() - m.at;
    if (!m.post) return;
    const format = frame.format;
    if (format !== "I420" && format !== "NV12") {
      failure = `the decoder gives ${format} frames, which this player does not show`;
      return;
    }
    const t0 = performance.now();
    const buf = new Uint8Array(frame.allocationSize());
    const layout = await frame.copyTo(buf);
    const dt = performance.now() - t0;
    decodeMs += dt;
    totalDecodeMs += dt;
    const w = frame.visibleRect.width, h = frame.visibleRect.height;
    const crows = Math.ceil(h / 2);
    const info = m.info;
    const cs = frame.colorSpace || {};
    const matrix = info[AU.matrix] || (cs.matrix === "bt709" ? 1 : cs.matrix === "smpte170m" ? 6 : cs.matrix === "bt470bg" ? 5 : 0);
    const nv12 = format === "NV12";
    const plane = (i, rows) => buf.subarray(layout[i].offset, layout[i].offset + layout[i].stride * rows);
    const f = {
      type: "frame",
      width: w, height: h, stride: layout[0].stride, cstride: layout[1].stride, rows: h, crows,
      chroma: 1, nv12, pts: info[AU.pts], tff: info[AU.tff] > 0, rff: info[AU.rff] > 0,
      progressiveFrame: info[AU.progressiveFrame] > 0,
      progressiveSequence: info[AU.progressiveSequence] > 0,
      rate: info[AU.rateNum] / info[AU.rateDen], matrix,
      concealed: 0, pictureType: 0, aspect: 0,
      // (the decoder's display size has the SPS's sample aspect ratio applied)
      dar: frame.displayWidth / frame.displayHeight,
      y: plane(0, h), cb: plane(1, crows), cr: nv12 ? null : plane(2, crows),
    };
    postMessage(f, [buf.buffer]);
  } finally {
    frame.close();
  }
}

function push(chunk, post) {
  let off = 0;
  while (off < chunk.length) {
    const n = Math.min(chunk.length - off, 188 * 512);
    const at = wasm.tb_input(n);
    new Uint8Array(mem.buffer, at, n).set(chunk.subarray(off, off + n));
    const t0 = performance.now();
    wasm.tb_push(n);
    const dt = performance.now() - t0;
    decodeMs += dt;
    totalDecodeMs += dt;
    off += n;
    bytes += n;
    if (post) drain();
  }
}

function drain() {
  if (wasm.tb_video_codec() === 2) decodeUnits(true);
  while (wasm.tb_video_next()) {
    decodedFrames++;
    totalFrames++;
    const info = f64(wasm.tb_frame_info(), 24);
    const stride = info[FI.stride], cstride = info[FI.cstride];
    const rows = info[FI.codedHeight], crows = info[FI.chromaHeight];
    const y = new Uint8Array(mem.buffer, wasm.tb_plane(0), stride * rows).slice();
    const cb = new Uint8Array(mem.buffer, wasm.tb_plane(1), cstride * crows).slice();
    const cr = new Uint8Array(mem.buffer, wasm.tb_plane(2), cstride * crows).slice();
    const f = {
      type: "frame",
      width: info[FI.width], height: info[FI.height], stride, cstride, rows, crows,
      chroma: info[FI.chroma], pts: info[FI.pts], tff: !!info[FI.tff], rff: !!info[FI.rff],
      progressiveFrame: !!info[FI.progressiveFrame],
      progressiveSequence: !!info[FI.progressiveSequence],
      rate: info[FI.rateNum] / info[FI.rateDen], matrix: info[FI.matrix],
      concealed: info[FI.concealed], pictureType: info[FI.pictureType], aspect: info[FI.aspect],
      // the display aspect (H.262 Table 6-3: 2 is 4:3, 3 16:9, 4 2.21:1; 1 square samples)
      dar: { 2: 4 / 3, 3: 16 / 9, 4: 2.21 }[info[FI.aspect]] ?? info[FI.width] / info[FI.height],
      y, cb, cr,
    };
    postMessage(f, [y.buffer, cb.buffer, cr.buffer]);
  }
  let n;
  while ((n = wasm.tb_audio_next())) {
    const info = f64(wasm.tb_audio_info(), 8);
    const pcm = new Float32Array(mem.buffer, wasm.tb_audio_ptr(), n * 2).slice();
    postMessage({ type: "audio", rate: info[0], pts: info[1], pcm }, [pcm.buffer]);
  }
}

function stats() {
  const s = f64(wasm.tb_stats(), 16);
  const o = { type: "stats", bytes };
  ST.forEach((k, i) => (o[k] = s[i]));
  const h264 = wasm.tb_video_codec() === 2;
  o.video = VIDEO[wasm.tb_video_codec()] || null;
  // the time this worker spends per frame: MPEG-2, in the core (demultiplexing and
  // decoding); H.264, in the core (demultiplexing) and copying each frame out, while the
  // decoding is the browser's, off this thread (its latency, decode() to output, beside)
  o.decodeMsPerFrame = decodedFrames ? decodeMs / decodedFrames : 0;
  o.decoderLatencyMs = h264 && decodedFrames ? latencyMs / decodedFrames : null;
  o.decoderQueue = vdec && vdec.state !== "closed" ? vdec.decodeQueueSize : null;
  o.unitsSkipped = unitsSkipped;
  o.decoderErrors = decoderErrors;
  o.codec = h264 ? codecName : null;
  o.failure = failure;
  o.totalDecodeMs = totalDecodeMs;
  o.totalFrames = totalFrames;
  decodeMs = 0;
  latencyMs = 0;
  decodedFrames = 0;
  postMessage(o);
}

async function stream(url, program) {
  abort = new AbortController();
  const res = await fetch(url, { signal: abort.signal, cache: "no-store" });
  if (!res.ok) throw new Error(`${url}: HTTP ${res.status}`);
  const reader = res.body.getReader();
  let last = performance.now();
  for (;;) {
    // the page shows frames in real time: a stream that comes faster (a file, a burst after
    // a stall) waits here, in the socket, not as decoded frames
    while (level > 45 || (vdec && vdec.decodeQueueSize > 30)) await new Promise((r) => setTimeout(r, 10));
    const { done, value } = await reader.read();
    if (done) break;
    push(value, true);
    if (performance.now() - last > 500) {
      stats();
      last = performance.now();
    }
  }
  stats();
  postMessage({ type: "end" });
}

// Decode speed alone: the whole file first, then decoding as fast as possible with no
// rendering (frames are taken and dropped).
async function bench(url, copy) {
  const res = await fetch(url, { cache: "no-store" });
  const data = new Uint8Array(await res.arrayBuffer());
  const t0 = performance.now();
  let off = 0;
  while (off < data.length) {
    const n = Math.min(data.length - off, 188 * 512);
    const at = wasm.tb_input(n);
    new Uint8Array(mem.buffer, at, n).set(data.subarray(off, off + n));
    wasm.tb_push(n);
    if (wasm.tb_video_codec() === 2) {
      decodeUnits(copy);
      // (the decoder's queue is kept short, as a live stream's would be)
      while (vdec && vdec.decodeQueueSize > 8) await new Promise((r) => vdec.addEventListener("dequeue", r, { once: true }));
    }
    while (wasm.tb_video_next()) totalFrames++;
    while (wasm.tb_audio_next()) {}
    off += n;
  }
  if (vdec) {
    await vdec.flush();
    await copying;
  }
  const ms = performance.now() - t0;
  const s = f64(wasm.tb_stats(), 16);
  postMessage({
    type: "bench", url, frames: totalFrames, ms, fps: (totalFrames * 1000) / ms,
    bytes: data.length, concealed: s[6], errors: s[5], audioFrames: s[7],
    video: VIDEO[wasm.tb_video_codec()] || null, codec: codecName, copy: !!copy,
    copyMsPerFrame: copy && totalFrames ? totalDecodeMs / totalFrames : null,
    unitsSkipped, decoderErrors, failure,
  });
}

onmessage = async (e) => {
  const m = e.data;
  try {
    if (m.type === "start") {
      await load();
      wasm.tb_init(m.program || 0);
      totalFrames = 0;
      totalDecodeMs = 0;
      bytes = 0;
      if (m.bench) await bench(m.url, m.copy);
      else await stream(m.url, m.program);
    } else if (m.type === "level") {
      level = m.frames;
    } else if (m.type === "stop") {
      if (abort) abort.abort();
      if (vdec && vdec.state !== "closed") vdec.close();
      vdec = null;
      meta.clear();
    }
  } catch (err) {
    if (err.name !== "AbortError") postMessage({ type: "error", message: String(err) });
  }
};
