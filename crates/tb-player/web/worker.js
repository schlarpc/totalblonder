// The decoding worker: fetches the program's transport stream (a streamed HTTP response),
// hands it to the WebAssembly core (tb_player.wasm: demultiplexer, MPEG-2 video and AC-3
// decoders) and posts decoded frames and audio to the page, with the transfer of their
// buffers (no copy on the way).
//
// H.264 video (stream_type 0x1B) is decoded by the browser (WebCodecs VideoDecoder, the
// hardware decoder where the browser has one): the core hands over its access units with
// their times and the decoder's configuration record; each decoded VideoFrame goes to the
// page as it is (transferred), which uploads it to a texture whatever its format (I420 and
// NV12 from Chrome, BGRX from Firefox) and closes it. A VideoFrame holds one of the
// decoder's output buffers until it is closed, so the access units wait here, coded, and go
// into the decoder only while the page holds fewer than AHEAD frames: decoded just in time,
// a bounded number at a time.
//
// Captions and audio tracks: the core decodes every caption service the program carries
// and reports the chosen one's screen at each change, with the PTS of the picture that made
// it ({type: "captions"}, shown by the page with that picture); it names the program's audio
// tracks and caption services from the PMT and the pictures ({type: "tracks"}, posted when
// they or the choices change), and switches its audio decoder to another track at the next
// PES packet of that track without touching the video.
//
// Messages in:  {type: "start", url, program, bench, post, hold}   {type: "stop"}
//               (hold: the frames the page may hold before the socket waits, default 45)
//               {type: "level", frames, received}: frames the page holds, frames it got
//               {type: "audio-track", pid}   {type: "captions", service}: service "cc1" to
//               "cc4", "s1" to "s63", or null (off)
// Messages out: {type: "frame", ...}  {type: "audio", ...}  {type: "stats", ...}
//               {type: "error", message}  {type: "end"}  {type: "bench", ...}
//               {type: "captions", pts, generation, screen}
//               {type: "tracks", audio, audioSelected, captions, captionSelected}
//               {type: "audio-switch", pid}: the audio from here on is that track's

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
let hold = 45;          // the socket is not read while the page holds more frames than this
let received = 0;       // frames the page had got, as it last said
let posted = 0;         // frames posted to the page

// H.264 through the browser's decoder
const AHEAD = 12;       // decoded frames the page may hold or have on the way (200 ms at 60 Hz)
const IN_FLIGHT = 16;   // access units in the decoder not yet out (its picture buffer at most)
const UNITS_MAX = 600;  // coded access units waiting (10 s at 60 Hz): beyond, to the next key
const UNITS_READ = 150; // the socket is not read while more than this wait
let units = [];         // coded access units waiting for the decoder: {info, data}
const records = new Map(); // configuration number → its record (the decoder's description)
let vdec = null;        // the VideoDecoder
let vdecConfig = -1;    // the configuration number it was configured with
let waitKey = true;     // nothing until a key access unit
let seq = 0;            // timestamps given to the decoder: a sequence number, see `meta`
const meta = new Map(); // seq → the access unit's description (and when it went in)
let inFlight = 0;       // access units given to the decoder and not out
let unitsSkipped = 0;   // access units dropped before a key one (a start, an error)
let decoderErrors = 0;
let errorsInARow = 0;   // decoder errors with no frame out between them
let latencyMs = 0;      // decode() to output, summed since the last stats
let codecName = null;
let failure = null;     // why the video is not shown, in the operator's words; null when it is
let benchPost = true;   // bench: whether decoded frames go to the page (else closed here)

// what the page and the embedding UI say when the browser cannot show the video
const CANNOT = "This browser can't show this channel's video.";
// ... and when it could, but not on this page: WebCodecs is [SecureContext] (W3C WebCodecs
// §4 VideoDecoder, §8.2 EncodedVideoChunk, §9.4 VideoFrame; so declared in Chromium's and
// Firefox's IDL), so a page reached over plain HTTP by a LAN address has no VideoDecoder
const INSECURE = "H.264 needs a secure page: open this UI over HTTPS, or through an SSH tunnel to localhost.";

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
const utf8 = new TextDecoder();
let tracksVersion = -1;

// a caption service's name to the core's number (0 off, 1-4 CC1-CC4, 0x100 + n service n);
// -1 for a name that is none
function captionCode(id) {
  if (id == null) return 0;
  const m = /^(cc|s)([0-9]+)$/.exec(String(id));
  if (!m) return -1;
  const n = Number(m[2]);
  if (m[1] === "cc") return n >= 1 && n <= 4 ? n : -1;
  return n >= 1 && n <= 63 ? 0x100 + n : -1;
}

const text = (addr, len) => utf8.decode(new Uint8Array(mem.buffer, addr, len));

// the caption screens that changed, and the tracks when they changed
function captionsAndTracks() {
  let n;
  while ((n = wasm.tb_caption_next())) {
    const info = f64(wasm.tb_caption_info(), 2);
    const screen = JSON.parse(text(wasm.tb_caption_ptr(), n));
    postMessage({ type: "captions", pts: info[0], generation: info[1], screen });
  }
  const v = wasm.tb_tracks_version();
  if (v !== tracksVersion) {
    tracksVersion = v;
    postMessage({ type: "tracks", ...JSON.parse(text(wasm.tb_tracks(), wasm.tb_tracks_len())) });
  }
}

function fail(why, what = CANNOT) {
  if (failure === what) return;
  failure = what;
  console.warn(`H.264: ${why}`);
  stats();
}

// a new decoder for configuration `n`, or the one there configured again
function configure(n) {
  const description = records.get(n);
  if (!description) return false;
  if (typeof VideoDecoder === "undefined") {
    if (!self.isSecureContext) fail("WebCodecs is only in a secure context (HTTPS or localhost)", INSECURE);
    else fail("this browser has no WebCodecs VideoDecoder");
    return false;
  }
  // RFC 6381 §3.3: avc1.PPCCLL from the record's profile, compatibility and level
  const codec = `avc1.${hex(description[1])}${hex(description[2])}${hex(description[3])}`;
  if (!vdec || vdec.state === "closed") {
    vdec = new VideoDecoder({
      output: (frame) => output(frame),
      error: (e) => {
        // the decoder is closed: a new one at the next key access unit
        decoderErrors++;
        if (++errorsInARow >= 3) fail(`${codec}: ${e.message}`);
        else console.warn(`H.264 decoder: ${codec}: ${e.message}`);
        vdec = null;
        vdecConfig = -1;
        waitKey = true;
        meta.clear();
        inFlight = 0;
      },
    });
    vdec.addEventListener("dequeue", feed);
  }
  vdec.configure({ codec, description, hardwareAcceleration: "no-preference", optimizeForLatency: true });
  vdecConfig = n;
  codecName = codec;
  return true;
}

// the core's H.264 access units, coded, into the queue
function takeUnits() {
  let n;
  while ((n = wasm.tb_au_next())) {
    const info = f64(wasm.tb_au_info(), 16).slice();
    // (the record of the access unit's configuration, as it is now: a later one may follow)
    if (!records.has(info[AU.config]) && wasm.tb_au_config_len()) {
      records.set(info[AU.config], new Uint8Array(mem.buffer, wasm.tb_au_config(), wasm.tb_au_config_len()).slice());
      for (const k of records.keys()) if (k < info[AU.config] - 4) records.delete(k);
    }
    units.push({ info, data: new Uint8Array(mem.buffer, wasm.tb_au_ptr(), n).slice() });
  }
  if (units.length > UNITS_MAX) {
    // (a page that does not take frames: start again at the next key access unit)
    unitsSkipped += units.length;
    units = [];
    waitKey = true;
  }
}

// frames the page holds or has on the way
const held = () => level + (posted - received);

// access units into the decoder, while the page has room for what comes out
function feed() {
  while (units.length && held() + inFlight < AHEAD + IN_FLIGHT && inFlight < IN_FLIGHT && held() < AHEAD) {
    const { info, data } = units.shift();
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
    const ts = seq++;
    meta.set(ts, { info, at: performance.now() });
    inFlight++;
    vdec.decode(new EncodedVideoChunk({ type: key ? "key" : "delta", timestamp: ts, data }));
  }
}

// a decoded frame: to the page as it is
function output(frame) {
  const m = meta.get(frame.timestamp);
  meta.delete(frame.timestamp);
  if (!m) {
    frame.close(); // (from before an error or a stop)
    return;
  }
  inFlight = Math.max(0, inFlight - 1);
  errorsInARow = 0;
  if (failure) {
    failure = null;
    stats();
  }
  decodedFrames++;
  totalFrames++;
  latencyMs += performance.now() - m.at;
  if (!benchPost) {
    frame.close();
    return;
  }
  const info = m.info;
  const cs = frame.colorSpace || {};
  const matrix = info[AU.matrix] || (cs.matrix === "bt709" ? 1 : cs.matrix === "smpte170m" ? 6 : cs.matrix === "bt470bg" ? 5 : 0);
  posted++;
  postMessage({
    type: "frame", video: frame,
    width: frame.displayWidth, height: frame.displayHeight,
    pts: info[AU.pts], tff: info[AU.tff] > 0, rff: info[AU.rff] > 0,
    progressiveFrame: info[AU.progressiveFrame] > 0,
    progressiveSequence: info[AU.progressiveSequence] > 0,
    rate: info[AU.rateNum] / info[AU.rateDen], matrix,
    concealed: 0, pictureType: 0, aspect: 0,
    // (the decoder's display size has the SPS's sample aspect ratio applied)
    dar: frame.displayWidth / frame.displayHeight,
  }, [frame]);
  feed();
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
  if (wasm.tb_video_codec() === 2) {
    takeUnits();
    feed();
  }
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
  captionsAndTracks();
}

function stats() {
  const s = f64(wasm.tb_stats(), 16);
  const o = { type: "stats", bytes };
  ST.forEach((k, i) => (o[k] = s[i]));
  const h264 = wasm.tb_video_codec() === 2;
  o.video = VIDEO[wasm.tb_video_codec()] || null;
  // the time this worker spends per frame: MPEG-2, in the core (demultiplexing and
  // decoding); H.264, in the core (demultiplexing), the decoding being the browser's, off
  // this thread (its latency, decode() to output, beside)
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
    while (level > hold || units.length > UNITS_READ) await new Promise((r) => setTimeout(r, 10));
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
// H.264: `post` sends the frames to the page (which must close them), else they are closed
// here as they come out.
async function bench(url, post) {
  benchPost = !!post;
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
      takeUnits();
      feed();
      // (the units wait for the decoder, as a live stream's do)
      while (units.length > 8) {
        await new Promise((r) => setTimeout(r, 0));
        feed();
      }
    }
    while (wasm.tb_video_next()) totalFrames++;
    while (wasm.tb_audio_next()) {}
    off += n;
  }
  while (units.length) {
    feed();
    await new Promise((r) => setTimeout(r, 0));
  }
  if (vdec) await vdec.flush();
  const ms = performance.now() - t0;
  const s = f64(wasm.tb_stats(), 16);
  postMessage({
    type: "bench", url, frames: totalFrames, ms, fps: (totalFrames * 1000) / ms,
    bytes: data.length, concealed: s[6], errors: s[5], audioFrames: s[7],
    video: VIDEO[wasm.tb_video_codec()] || null, codec: codecName, posted: benchPost,
    unitsSkipped, decoderErrors, failure,
  });
}

onmessage = async (e) => {
  const m = e.data;
  try {
    if (m.type === "start") {
      hold = m.hold ?? 45;
      await load();
      wasm.tb_init(m.program || 0);
      tracksVersion = -1;
      totalFrames = 0;
      totalDecodeMs = 0;
      bytes = 0;
      if (m.bench) await bench(m.url, m.post);
      else await stream(m.url, m.program);
    } else if (m.type === "audio-track") {
      if (!wasm) return;
      if (wasm.tb_select_audio(Number(m.pid) >>> 0)) postMessage({ type: "audio-switch", pid: Number(m.pid) });
      captionsAndTracks();
    } else if (m.type === "captions") {
      if (!wasm) return;
      const code = captionCode(m.service);
      if (code >= 0) wasm.tb_select_captions(code);
      captionsAndTracks();
    } else if (m.type === "level") {
      level = m.frames;
      received = m.received ?? received;
      if (wasm && vdec) feed();
    } else if (m.type === "stop") {
      if (abort) abort.abort();
      if (vdec && vdec.state !== "closed") vdec.close();
      vdec = null;
      meta.clear();
      units = [];
    }
  } catch (err) {
    if (err.name !== "AbortError") postMessage({ type: "error", message: String(err) });
  }
};
