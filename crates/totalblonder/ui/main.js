// The operator's UI (SPEC §13.8): two screens over the control API of this same server.
// GET /api/live is polled about twice a second (one request at a time, If-None-Match); the
// events are read when its `events_last` moves; the modulator every two seconds while its
// screen is shown.

import { call, Polled } from './api.js';
import { esc, clock } from './fmt.js';
import * as overview from './overview.js';
import * as lineup from './lineup.js';
import * as modulator from './modulator.js';

const $ = (id) => document.getElementById(id);
const live = new Polled('/api/live');
const LIVE_EVERY = 500;
const STALE_AFTER = 3000;
const LOG_KEPT = 200;
let lastEvent = 0;
let lastLive = null;
let started = null; // the server's start, as the live document says it

// ---------------------------------------------------------------- tabs, on the URL's hash
const tabs = { overview: $('tab-overview'), lineup: $('tab-lineup') };
function show(name) {
  if (!tabs[name]) name = 'overview';
  for (const [k, b] of Object.entries(tabs)) {
    b.setAttribute('aria-selected', String(k === name));
    b.tabIndex = k === name ? 0 : -1;
    $(k).hidden = k !== name;
  }
  if (name === 'lineup') { lineup.load(); modulator.poll(); }
}
for (const [k, b] of Object.entries(tabs)) b.addEventListener('click', () => { location.hash = k; });
$('tab-overview').parentElement.addEventListener('keydown', (e) => {
  if (!['ArrowRight', 'ArrowLeft', 'Home', 'End'].includes(e.key)) return;
  e.preventDefault();
  const next = document.activeElement === tabs.overview ? tabs.lineup : tabs.overview;
  next.focus();
  location.hash = next.id.slice(4);
});
addEventListener('hashchange', () => show(location.hash.slice(1)));

// ---------------------------------------------------------------- header and alarms
function header(d, stale) {
  const h = $('ro-health');
  h.textContent = d.health.ok ? 'ok' : 'degraded';
  h.className = `v ${stale ? 'is-stale' : d.health.ok ? 'is-ok' : 'is-warn'}`;
  const reasons = d.health.reasons.map((r) => `<li>degraded: ${esc(r)}</li>`).join('');
  if ($('health').innerHTML !== reasons) $('health').innerHTML = reasons;
  $('ro-gen').textContent = d.generation ?? '—';
  $('ro-car').textContent = `${d.carriers.length} / 16`;
  $('ro-t').textContent = clock(d.at_unix_ms);
  $('ro-t').className = `v ${stale ? 'is-bad' : ''}`;
}

const STATE = { new: 'new', acknowledged: 'acknowledged', cleared: 'cleared · ack to reset' };
const items = new Map(); // key → its <li>, updated in place so a button stays under the pointer
function setText(el, t) { if (el.textContent !== t) el.textContent = t; }
function alarms(a) {
  const list = a.alarms;
  $('alarms-none').hidden = list.length > 0;
  $('alarm-count').textContent = `${list.length} on the list`;
  const host = $('alarms');
  for (const [k, li] of items) {
    if (!list.some((x) => x.key === k)) { li.remove(); items.delete(k); }
  }
  list.forEach((x, i) => {
    let li = items.get(x.key);
    if (!li) {
      li = document.createElement('li');
      li.innerHTML = '<span class="lamp" aria-hidden="true"></span><span class="t"><span class="tt"></span> <span class="st"></span></span><span class="d"></span><span class="when"></span><button type="button" class="push"></button>';
      li.querySelector('button').dataset.ack = x.key;
      items.set(x.key, li);
    }
    const st = x.state === 'cleared' ? 'ringback' : x.state === 'acknowledged' ? 'ack' : 'new';
    const cls = `alarm sev-${x.severity} st-${st}`;
    if (li.className !== cls) li.className = cls;
    setText(li.querySelector('.tt'), x.title);
    setText(li.querySelector('.st'), `${x.severity} · ${STATE[x.state]}`);
    setText(li.querySelector('.d'), x.detail);
    setText(li.querySelector('.when'), `${x.origin} · raised ${clock(x.raised_at_unix_ms)}${x.count > 1 ? ` · ${x.count} times` : ''}${x.cleared_at_unix_ms ? ` · cleared ${clock(x.cleared_at_unix_ms)}` : ''}`);
    const b = li.querySelector('button');
    b.hidden = x.state === 'acknowledged';
    b.dataset.seq = x.seq;
    const word = x.state === 'cleared' ? 'Reset' : 'Ack';
    setText(b, word);
    b.setAttribute('aria-label', `${x.state === 'cleared' ? 'Reset' : 'Acknowledge'} ${x.title}`);
    if (host.children[i] !== li) host.insertBefore(li, host.children[i] ?? null);
  });
  const b = $('alarm-btn');
  b.className = `push alarm-btn${a.new ? ' has-new' : a.cleared ? ' has-ring' : list.length ? ' has-ack' : ''}`;
  $('alarm-btn-t').textContent = list.length ? `${list.length} alarm${list.length > 1 ? 's' : ''}${a.new ? ` · ${a.new} new` : ''}` : 'No alarms';
  $('ack-all').disabled = !(a.new || a.cleared);
}

async function ack(path) {
  const a = await call('POST', path);
  $('alarm-err').hidden = a.ok;
  $('alarm-err').textContent = a.ok ? '' : `${path}: ${a.error}`;
  if (a.ok) alarms(a.body);
  live.tag = null;
}
$('alarms').addEventListener('click', (e) => {
  const b = e.target.closest('[data-ack]');
  if (b) ack(`/api/alarms/${encodeURIComponent(b.dataset.ack)}/ack?seq=${b.dataset.seq}`);
});
const shownSeq = () => Math.max(0, ...(lastLive?.alarms.alarms ?? []).map((x) => x.seq));
$('ack-all').addEventListener('click', () => ack(`/api/alarms/ack?through=${shownSeq()}`));
$('alarm-btn').addEventListener('click', () => {
  location.hash = 'overview';
  $('alarms').closest('.unit').scrollIntoView({ block: 'center' });
  if (lastLive?.alarms.new || lastLive?.alarms.cleared) ack(`/api/alarms/ack?through=${shownSeq()}`);
});

// ---------------------------------------------------------------- the event log
async function events() {
  const a = await call('GET', `/api/events?since=${lastEvent}`);
  if (!a.ok) return;
  const log = $('log');
  if (a.body.lost && lastEvent > 0) {
    log.insertAdjacentHTML('afterbegin', '<li><span class="tm">…</span><span class="sev-minor">(events were lost: more came than the server keeps)</span></li>');
  }
  for (const e of a.body.events) {
    log.insertAdjacentHTML('afterbegin', `<li><span class="tm">${clock(e.at_unix_ms)}</span><span class="sev-${e.level}">${esc(e.text)}</span></li>`);
  }
  while (log.children.length > LOG_KEPT) log.lastElementChild.remove();
  lastEvent = a.body.last;
}

// ---------------------------------------------------------------- polling
async function tick() {
  const a = await live.poll();
  const stale = performance.now() - live.at > STALE_AFTER;
  const conn = $('conn');
  if (a && !a.ok && a.status !== 304) {
    conn.hidden = false;
    conn.textContent = `GET /api/live: ${a.error}. Retrying.`;
  } else if (stale && live.at) {
    conn.hidden = false;
    conn.textContent = 'No answer from the server for a while: the values shown are old (the control API answers one request at a time; a reload holds it).';
  } else {
    conn.hidden = true;
  }
  const d = live.body;
  if (d) {
    if (d !== lastLive || stale) {
      header(d, stale);
      overview.draw(d, stale);
      alarms(d.alarms);
      lineup.onLive(d);
      lastLive = d;
    }
    if (d.events_last < lastEvent || (started && d.started_at_unix_ms !== started)) {
      // (the ids start again with the server: it restarted)
      $('log').insertAdjacentHTML('afterbegin', `<li><span class="tm">${clock(d.at_unix_ms)}</span><span class="sev-minor">(the server restarted: the alarms and events below the line are the old run's)</span></li>`);
      lastEvent = 0;
    }
    started = d.started_at_unix_ms;
    if (d.events_last > lastEvent) await events();
  }
}

let devTimer = 0;
async function loop() {
  const t = performance.now();
  await tick();
  if (!$('lineup').hidden && t - devTimer > 2000) { devTimer = t; modulator.poll(); }
  setTimeout(loop, Math.max(0, LIVE_EVERY - (performance.now() - t)));
}

lineup.bind();
modulator.bind(() => lineup.draw());
show(location.hash.slice(1));
loop();
requestAnimationFrame(overview.glide);
