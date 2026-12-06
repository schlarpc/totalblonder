// The decoding worker: fetches the program's transport stream (a streamed HTTP response),
// hands it to the WebAssembly core (tb_player.wasm: demultiplexer, MPEG-2 video and AC-3
// decoders) and posts decoded frames and audio to the page, with the transfer of their
// buffers (no copy on the way).
//
// Messages in:  {type: "start", url, program, bench}   {type: "stop"}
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
];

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
  o.decodeMsPerFrame = decodedFrames ? decodeMs / decodedFrames : 0;
  o.totalDecodeMs = totalDecodeMs;
  o.totalFrames = totalFrames;
  decodeMs = 0;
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
    while (level > 45) await new Promise((r) => setTimeout(r, 10));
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
async function bench(url) {
  const res = await fetch(url, { cache: "no-store" });
  const data = new Uint8Array(await res.arrayBuffer());
  const t0 = performance.now();
  let off = 0;
  while (off < data.length) {
    const n = Math.min(data.length - off, 188 * 512);
    const at = wasm.tb_input(n);
    new Uint8Array(mem.buffer, at, n).set(data.subarray(off, off + n));
    wasm.tb_push(n);
    while (wasm.tb_video_next()) totalFrames++;
    while (wasm.tb_audio_next()) {}
    off += n;
  }
  const ms = performance.now() - t0;
  const s = f64(wasm.tb_stats(), 16);
  postMessage({
    type: "bench", url, frames: totalFrames, ms, fps: (totalFrames * 1000) / ms,
    bytes: data.length, concealed: s[6], errors: s[5], audioFrames: s[7],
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
      if (m.bench) await bench(m.url);
      else await stream(m.url, m.program);
    } else if (m.type === "level") {
      level = m.frames;
    } else if (m.type === "stop") {
      if (abort) abort.abort();
    }
  } catch (err) {
    if (err.name !== "AbortError") postMessage({ type: "error", message: String(err) });
  }
};
