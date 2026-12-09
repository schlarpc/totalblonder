// The Watch page (SPEC §13.8): one channel at a time, live, in a console window. The picture
// is the tuner's player (/player/, SPEC §13.6) in a frame of this same origin, playing
// /stream/<program id>; it posts its readouts here twice a second (with the program's audio
// tracks and caption services), and takes another channel, a track, a caption service or a
// stop by message. Beside it: the player's readouts, the program as the live document says
// it, with the source force (POST /api/program/{id}/source, at once), and the other programs
// of its carrier. Watch links are drawn only for the programs GET /api/channels lists: a
// server that does not serve viewing has none.

import { call } from './api.js';
import { captionsWord, esc, mbps } from './fmt.js';

const $ = (id) => document.getElementById(id);
let channels = null;   // [{id, carrier, number, url, …}], or null: viewing is not served
let watching = null;   // {id, url}
let frame = null;      // the player's frame while a channel is watched
let live = null;       // the last live document
let onChange = () => {};

/** Reads the channels that can be watched; `changed` is called when they come or change. */
export async function load() {
  const a = await call('GET', '/api/channels');
  const next = a.ok && Array.isArray(a.body) ? a.body : null;
  if (JSON.stringify(next) !== JSON.stringify(channels)) {
    channels = next;
    drawChannels();
    onChange();
  }
}

/** Where the program with id `id` is watched (wherever it is on the air), or null. */
export function urlOf(id) {
  return channels?.find((c) => c.id === id)?.url ?? null;
}

/** A Watch link for the program with id `id` (empty when it cannot be watched here). */
export function button(id, label) {
  if (!urlOf(id)) return '';
  const on = watching?.id === id;
  return `<a class="btn watch" href="#watch/${encodeURIComponent(id)}" aria-label="Watch ${esc(label)}"${on ? ' aria-current="true"' : ''}>${on ? 'Watching' : 'Watch'}</a>`;
}

const program = (id) => {
  for (const c of live?.carriers ?? []) {
    const p = c.programs.find((x) => x.id === id);
    if (p) return { c, p };
  }
  return null;
};
const labelOf = (id) => {
  const e = program(id);
  return e ? `${e.p.virtual_channel} ${e.p.short_name}` : id;
};

/** Shows the page for program `id` (null: the page with nothing chosen). */
export function open(id) {
  if (id == null || id === watching?.id) { draw(); return; }
  const url = urlOf(id);
  if (!url) {
    // (the channel list may not be read yet: try again once it is)
    if (channels == null) load().then(() => { if (urlOf(id)) open(id); });
    draw();
    return;
  }
  watching = { id, url };
  $('viewer-err').hidden = true;
  for (const el of $('viewer-ro').querySelectorAll('td')) el.textContent = '—';
  for (const s of ['w-audio', 'w-cc']) { $(s).replaceChildren(); $(s).dataset.items = ''; $(s).disabled = true; }
  if (frame) {
    // (the player switches in place: its decoder and audio stay open)
    frame.contentWindow?.postMessage({ type: 'watch', url }, location.origin);
  } else {
    frame = document.createElement('iframe');
    // (same origin: the player may start its audio from the click that opened it)
    frame.allow = 'autoplay; fullscreen';
    frame.src = `/player/?embed&stream=${encodeURIComponent(url)}`;
    $('viewer-screen').appendChild(frame);
  }
  frame.title = `Picture of ${labelOf(id)}`;
  // (the channel before's last picture is not left on the screen while this one tunes)
  screen('Tuning…');
  draw();
  onChange();
}

/** Covers the picture with `text` (a channel tuning, or one that cannot be shown), or, with
 * none, shows the picture. Until 2026-12-08 a channel that could not be shown left the last
 * picture of the one before under a small line of the player's (owner's walkthrough). */
function screen(text, bad = false) {
  const m = $('w-msg');
  if (m.textContent !== (text ?? '')) m.textContent = text ?? '';
  m.hidden = !text;
  m.classList.toggle('is-bad', bad);
  if (frame) frame.style.visibility = text ? 'hidden' : '';
}

/** Stops the channel: the frame goes, and with it the player's stream, decoder and audio. */
export function close() {
  if (!watching) return;
  watching = null;
  frame?.remove();
  frame = null;
  screen(null);
  draw();
  onChange();
}

const send = (m) => frame?.contentWindow?.postMessage(m, location.origin);

// ------------------------------------------------------------------ drawing

function drawChannels() {
  const sel = $('w-ch');
  const items = (channels ?? []).map((c) => [c.id, labelOf(c.id)]);
  const want = JSON.stringify([items, watching?.id ?? '']);
  if (sel.dataset.items === want) return;
  sel.dataset.items = want;
  sel.replaceChildren(new Option(channels?.length ? 'Pick a channel' : 'No channels', ''), ...items.map(([v, l]) => new Option(l, v)));
  sel.value = watching?.id ?? '';
  $('w-prev').disabled = $('w-next').disabled = !channels?.length;
}

/** The page: the console's title, the program's box and its carrier's programs. */
function draw() {
  drawChannels();
  const id = watching?.id;
  const e = id ? program(id) : null;
  $('viewer-t').textContent = id ? `Watch: ${labelOf(id)}` : 'Watch';
  $('viewer-where').textContent = e ? [`Carrier ${e.c.id}`, e.c.rf_channel != null ? `RF ${e.c.rf_channel}` : null, `Program ${e.p.number}`].filter(Boolean).join(', ') : '';
  $('w-idle').hidden = !!id;
  $('w-sbar').hidden = !id;
  $('w-prog').hidden = !e;
  $('w-car-box').hidden = !e;
  $('w-close').disabled = !id;
  $('w-full').disabled = !id;
  if (!e) return;
  const { c, p } = e;
  $('w-set').href = `#lineup/${encodeURIComponent(id)}`;
  const fmt = p.rung > 0 ? `<span class="is-warn">${esc(p.format)}</span> <span class="dim">(${esc(p.formats[0])})</span>` : esc(p.format);
  const codec = p.codec === 'h264' ? ' H.264' : ' MPEG-2';
  setHTML('w-fmt', `${fmt}${codec}`);
  const src = p.forced !== 'auto' ? `${p.source}, forced` : p.source === 'none' ? '—' : p.source;
  // (the input the source on the air comes from, when it is one)
  const input = p.source === 'live' ? p.live_input : p.source === 'standby' ? p.standby_input : null;
  setHTML('w-src', `<span class="${p.source === 'slate' ? 'is-bad' : p.source === 'standby' || p.forced !== 'auto' ? 'is-warn' : ''}">${esc(src)}</span>${input ? ` <span class="dim">(${esc(input)})</span>` : ''}`);
  setHTML('w-rate', `${mbps(p.produced_bps ?? p.granted_bps)} of ${mbps(p.max_bps)} Mb/s`);
  setHTML('w-csrc', esc(captionsWord(p)));
  const f = $('w-force');
  if (document.activeElement !== f && f.dataset.id !== id) { f.value = p.forced; f.dataset.id = id; }
  $('w-car-h').textContent = `Carrier ${c.id}`;
  const rows = c.programs.map((q) => {
    const on = q.id === id;
    const qf = q.rung > 0 ? `<span class="is-warn">${esc(q.format)}</span> <span class="dim">(${esc(q.formats[0])})</span>` : esc(q.format);
    const qs = q.source === 'live' ? 'live' : `<span class="${q.source === 'slate' ? 'is-bad' : 'is-warn'}">${esc(q.source)}</span>`;
    return `<tr${on ? ' class="on"' : ''}><td>${esc(q.virtual_channel)}</td><td>${esc(q.short_name)}</td><td>${qf}</td><td>${qs}</td><td class="n">${mbps(q.produced_bps ?? q.granted_bps)}</td><td>${on ? 'Watching' : urlOf(q.id) ? `<a class="btn watch" href="#watch/${encodeURIComponent(q.id)}">Watch</a>` : ''}</td></tr>`;
  }).join('');
  setHTML('w-car', rows);
}

function setHTML(id, html) {
  const el = $(id);
  if (el.innerHTML !== html) el.innerHTML = html;
}

/** A new live document: the program's box follows it. */
export function onLive(d) {
  live = d;
  draw();
}

const ms = (v, digits = 0) => (v == null ? '—' : `${v.toFixed(digits)} ms`);

/** Fills a select with `items` ([value, label]) and the choice, unless a person is in it. */
function fill(sel, items, chosen) {
  const want = JSON.stringify(items);
  if (sel.dataset.items !== want) {
    sel.dataset.items = want;
    sel.replaceChildren(...items.map(([v, l]) => new Option(l, v)));
  }
  if (document.activeElement !== sel) sel.value = chosen;
}

function readouts(r) {
  if (!watching || r.url !== watching.url) return;
  const set = (id, text, bad = false) => {
    const el = $(id);
    if (el.textContent !== text) el.textContent = text;
    el.classList.toggle('is-bad', bad);
  };
  const picture = r.width
    ? `${r.width}×${r.height} ${r.rate.toFixed(2)}${r.interlaced ? 'i' : 'p'}`
    : '—';
  set('vr-pic', r.video ? `${picture} ${r.video}` : picture);
  set('vr-frames', `${r.shown} shown, ${r.dropped} dropped`, r.dropped > 0);
  // (the video against the audio it is timed by; without sound, against the page's clock)
  set('vr-av', r.avOffsetMs == null ? 'A/V —' : r.clock === 'audio' ? `A/V ${r.avOffsetMs >= 0 ? '+' : ''}${r.avOffsetMs.toFixed(0)} ms` : 'no sound');
  set('vr-buf', ms(r.audioBufferMs), r.underruns > 0);
  // (a page that is not a secure context, plain HTTP by a LAN address, has no AudioWorklet:
  // the player plays through a ScriptProcessorNode, later by its buffer; SPEC §13.6)
  set('vr-apath', { worklet: 'AudioWorklet', script: 'ScriptProcessor' }[r.audioPath] ?? '—');
  set('vr-dec', r.decodeMsPerFrame == null ? '—' : `${r.decodeMsPerFrame.toFixed(1)} ms per frame`);
  set('vr-in', `${(r.bytes / 1e6).toFixed(1)} MB`);
  const errs = r.ccErrors + r.transportErrors;
  // (the video not shown at all comes first: the stream's errors say nothing then)
  set('vr-err', r.failure ? 'video not shown' : errs ? `${r.ccErrors} continuity, ${r.transportErrors} transport` : 'none', !!r.failure || errs > 0);
  set('w-drop', `${r.dropped} dropped`, r.dropped > 0);
  const why = r.failure || r.ended;
  set('w-state', why ? 'Stopped' : r.shown ? 'Playing' : 'Tuning', !!why);
  $('w-lamp').className = `sq ${why ? 'r' : r.shown ? 'g' : ''}`;
  $('viewer-err').hidden = !why;
  $('viewer-err').textContent = why ?? '';
  // (the picture once it comes; until then, or when it cannot be shown, a message over it)
  screen(why ?? (r.shown ? null : 'Tuning…'), !!why);
  // the program's audio tracks and caption services, as the player found them
  const tracks = (r.audioTracks ?? []).map((a) => [String(a.pid), a.label]);
  fill($('w-audio'), tracks, String(r.audioTrack ?? ''));
  $('w-audio').disabled = tracks.length < 2;
  const chosen = (r.audioTracks ?? []).find((a) => a.pid === r.audioTrack);
  set('w-atrack', chosen ? `${chosen.codec} ${chosen.label}` : 'no audio');
  const cc = (r.captionServices ?? []).map((c) => [c.id, c.present ? c.label : `${c.label}, announced`]);
  fill($('w-cc'), [['', 'Off'], ...cc], r.captions ?? '');
  $('w-cc').disabled = cc.length === 0;
  setHTML('w-alist', (r.audioTracks ?? []).map((a) => esc(a.label)).join(', ') || 'none');
  setHTML('w-clist', (r.captionServices ?? []).map((c) => esc(c.label)).join(', ') || 'none');
}

/** Moves to the channel `step` places along the list. */
function step(by) {
  if (!channels?.length) return;
  const i = channels.findIndex((c) => c.id === watching?.id);
  const next = channels[(i + by + channels.length) % channels.length];
  location.hash = `watch/${encodeURIComponent(next.id)}`;
}

const FORCED = { auto: 'automatic', standby: 'forced to standby', slate: 'forced to the slate' };

async function force() {
  const id = watching?.id;
  if (!id) return;
  const to = $('w-force').value;
  const b = $('w-force-btn');
  b.disabled = true;
  const a = await call('POST', `/api/program/${encodeURIComponent(id)}/source?force=${to}`);
  b.disabled = false;
  const msg = $('w-force-msg');
  msg.hidden = false;
  msg.className = a.ok ? 'note' : 'err';
  msg.textContent = a.ok ? `${labelOf(id)}: ${FORCED[a.body.force] ?? a.body.force}.` : `Force ${labelOf(id)}: ${a.error}`;
}

/** Binds the controls; `changed` redraws the pages that hold Watch links. */
export function bind(changed) {
  onChange = changed;
  $('w-ch').addEventListener('change', (e) => {
    location.hash = e.target.value ? `watch/${encodeURIComponent(e.target.value)}` : 'watch';
  });
  $('w-prev').addEventListener('click', () => step(-1));
  $('w-next').addEventListener('click', () => step(1));
  $('w-audio').addEventListener('change', (e) => send({ type: 'audio-track', pid: Number(e.target.value) }));
  $('w-cc').addEventListener('change', (e) => send({ type: 'captions', service: e.target.value || null }));
  $('w-full').addEventListener('click', () => $('viewer-screen').requestFullscreen?.());
  $('w-close').addEventListener('click', () => { close(); location.hash = 'watch'; });
  $('w-force-btn').addEventListener('click', force);
  addEventListener('message', (e) => {
    if (e.origin !== location.origin || !frame || e.source !== frame.contentWindow) return;
    if (e.data?.type === 'tuner-readouts') readouts(e.data);
  });
}
