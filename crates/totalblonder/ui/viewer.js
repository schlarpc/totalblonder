// The viewer (SPEC §13.8): one channel at a time, live, in a panel above the screens. The
// picture is the tuner's player (/player/, SPEC §13.6) in a frame of this same origin,
// playing /stream/<carrier>/<program>; it posts its readouts here twice a second, and takes
// another channel or a stop by message. Watch controls are drawn only for the programs
// GET /api/channels lists: a server that does not serve viewing has none.

import { call } from './api.js';
import { esc } from './fmt.js';

const $ = (id) => document.getElementById(id);
let channels = null;   // [{carrier, program, url}], or null: viewing is not served
let watching = null;   // {url, label}
let frame = null;      // the player's frame while a channel is watched
let onChange = () => {};

/** Reads the channels that can be watched; `changed` is called when they come or change. */
export async function load() {
  const a = await call('GET', '/api/channels');
  const next = a.ok && Array.isArray(a.body) ? a.body : null;
  if (JSON.stringify(next) !== JSON.stringify(channels)) {
    channels = next;
    onChange();
  }
}

/** Where program `number` of carrier `carrier` is watched, or null. */
export function urlOf(carrier, number) {
  return channels?.find((c) => c.carrier === carrier && c.program === number)?.url ?? null;
}

/** A Watch button for a program (empty when it cannot be watched here). */
export function button(carrier, number, label) {
  const url = urlOf(carrier, number);
  if (!url) return '';
  const on = watching?.url === url;
  return `<button type="button" class="push watch" data-watch="${esc(url)}" data-label="${esc(label)}" aria-pressed="${on}" aria-label="Watch ${esc(label)}">Watch</button>`;
}

function mark() {
  document.querySelectorAll('[data-watch]').forEach((b) => {
    b.setAttribute('aria-pressed', String(watching?.url === b.dataset.watch));
  });
}

function open(url, label) {
  watching = { url, label };
  $('viewer').hidden = false;
  $('viewer-t').textContent = `Watching ${label}`;
  $('viewer-err').hidden = true;
  for (const el of $('viewer-ro').querySelectorAll('dd')) el.textContent = '—';
  if (frame) {
    // (the player switches in place: its decoder and audio stay open)
    frame.contentWindow?.postMessage({ type: 'watch', url }, location.origin);
  } else {
    frame = document.createElement('iframe');
    // (same origin: the player may start its audio from the click that opened it)
    frame.allow = 'autoplay';
    frame.src = `/player/?embed&stream=${encodeURIComponent(url)}`;
    $('viewer-screen').appendChild(frame);
  }
  frame.title = `Picture of ${label}`;
  mark();
}

function close() {
  watching = null;
  // (the frame goes, and with it the player's stream, decoder and audio)
  frame?.remove();
  frame = null;
  $('viewer').hidden = true;
  mark();
}

const ms = (v, digits = 0) => (v == null ? '—' : `${v.toFixed(digits)} ms`);

function readouts(r) {
  if (!watching || r.url !== watching.url) return;
  const set = (id, text, bad = false) => {
    const el = $(id);
    if (el.textContent !== text) el.textContent = text;
    el.classList.toggle('is-bad', bad);
  };
  const picture = r.width
    ? `${r.width}×${r.height}${r.interlaced ? 'i' : 'p'} ${r.rate.toFixed(2)}`
    : '—';
  set('vr-pic', r.video ? `${picture} ${r.video}` : picture);
  set('vr-frames', `${r.shown} shown, ${r.dropped} dropped`);
  // (the video against the audio it is timed by; without sound, against the page's clock)
  set('vr-av', r.avOffsetMs == null ? '—' : r.clock === 'audio' ? `${r.avOffsetMs >= 0 ? '+' : ''}${r.avOffsetMs.toFixed(0)} ms` : 'no sound');
  set('vr-buf', ms(r.audioBufferMs), r.underruns > 0);
  set('vr-dec', r.decodeMsPerFrame == null ? '—' : `${r.decodeMsPerFrame.toFixed(1)} ms/frame`);
  set('vr-in', `${(r.bytes / 1e6).toFixed(1)} MB`);
  const errs = r.ccErrors + r.transportErrors;
  // (the video not shown at all comes first: the stream's errors say nothing then)
  set('vr-err', r.failure ? 'video not shown' : errs ? `${r.ccErrors} continuity, ${r.transportErrors} transport` : 'none', !!r.failure || errs > 0);
  const why = r.failure || r.ended;
  $('viewer-err').hidden = !why;
  $('viewer-err').textContent = why ?? '';
}

/** Binds the controls; `changed` redraws the screens that hold Watch buttons. */
export function bind(changed) {
  onChange = changed;
  document.addEventListener('click', (e) => {
    const b = e.target.closest('[data-watch]');
    if (!b) return;
    if (watching?.url === b.dataset.watch) close();
    else open(b.dataset.watch, b.dataset.label);
  });
  $('viewer-close').addEventListener('click', close);
  addEventListener('message', (e) => {
    if (e.origin !== location.origin || !frame || e.source !== frame.contentWindow) return;
    if (e.data?.type === 'tuner-readouts') readouts(e.data);
  });
  addEventListener('keydown', (e) => {
    if (e.key === 'Escape' && watching && $('viewer').contains(document.activeElement)) close();
  });
}
