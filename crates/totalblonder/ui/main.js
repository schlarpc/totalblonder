// The operator's UI (SPEC §13.8): pages over the control API of this same server, chosen in the
// tree on the left (the URL's hash); Watch (viewer.js) plays one channel live. GET /api/live
// is polled about twice a second (one request at a time, If-None-Match); the events are read
// when its `events_last` moves; the modulator every two seconds (the Status page says its
// mode). An answer 401 (no token, or one the server refuses, SPEC §13.1) shows the sign-in
// box and stops the polling until a token is saved that the server takes; Watch and its
// stream need none.

import { Polled, call, token, saveToken, forgetToken, onRefused } from './api.js';
import { esc, clock, duration, iso } from './fmt.js';
import * as overview from './overview.js';
import * as lineup from './lineup.js';
import * as modulator from './modulator.js';
import * as viewer from './viewer.js';
import * as help from './help.js';

const $ = (id) => document.getElementById(id);
const live = new Polled('/api/live');
const LIVE_EVERY = 500;
const STALE_AFTER = 3000;
const LOG_KEPT = 200;
const RECENT = 5;
let lastEvent = 0;
let lastLive = null;
let wasStale = false;
let started = null; // the server's start, as the live document says it
let lastGeneration; // the plan's generation the channels were read at

// ---------------------------------------------------------------- pages, on the URL's hash
const PAGES = ['status', 'events', 'lineup', 'inputs', 'carriers', 'watch', 'modulator'];
/** The line-up's three pages are one section: they share the pending changes. */
const SECTION = { inputs: 'lineup', carriers: 'lineup' };
const SECTIONS = ['status', 'events', 'lineup', 'watch', 'modulator'];
function show(hash) {
  // (a field being typed in is committed before its page goes: its change is a pending one)
  if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
  // (a page may take a query after its path: #carriers?add=9 opens Carriers with slot 9 chosen)
  const [path, query] = hash.split('?');
  const [name, ...rest] = path.split('/');
  const page = PAGES.includes(name) ? name : 'status';
  const section = SECTION[page] ?? page;
  for (const p of SECTIONS) $(`page-${p}`).hidden = p !== section;
  for (const a of document.querySelectorAll('.nav a[data-page]')) {
    if (a.dataset.page === page) a.setAttribute('aria-current', 'page');
    else a.removeAttribute('aria-current');
  }
  const id = rest.length ? decodeURIComponent(rest.join('/')) : null;
  if (section === 'lineup') lineup.open(page, id, new URLSearchParams(query ?? ''));
  // (one channel plays while its page is shown; leaving the page stops it)
  if (page === 'watch') viewer.open(id); else viewer.close();
  if (page === 'modulator') modulator.poll();
}
addEventListener('hashchange', () => { if (!signedOut) show(location.hash.slice(1)); });

// ---------------------------------------------------------------- the band and the strip
function header(d, stale) {
  $('m-up').textContent = duration(Math.round((d.at_unix_ms - d.started_at_unix_ms) / 1000));
  $('m-at').textContent = clock(d.at_unix_ms);
  $('m-at').title = iso(d.at_unix_ms);
  // (health is said only when it is not ok)
  const reasons = d.health.reasons.map((r) => `<span><span class="sq a" aria-hidden="true"></span>Degraded: <b class="is-warn">${esc(r)}</b></span>`).join('');
  if ($('health').innerHTML !== reasons) $('health').innerHTML = reasons;
  $('ro-car').textContent = `${d.carriers.length} of 16`;
  const away = d.inputs.filter((i) => i.present === false).length;
  $('st-away').hidden = away === 0;
  $('st-away').innerHTML = `<span class="sq a" aria-hidden="true"></span>Inputs <b class="is-warn">${away} away</b>`;
  document.querySelector('.strip').classList.toggle('is-stale', stale);
  document.body.classList.toggle('is-stale', stale);
}

// ---------------------------------------------------------------- alarms
const SEV = { major: ['r', 'Major'], minor: ['a', 'Minor'], info: ['', 'Info'] };
const STATE = { new: 'New', acknowledged: 'Acknowledged', cleared: 'Cleared' };
const rows = new Map(); // key → its <tr>, updated in place so a button stays under the pointer
function setText(el, t) { if (el.textContent !== t) el.textContent = t; }
function alarms(a) {
  const list = a.alarms;
  $('alarms-none').hidden = list.length > 0;
  setText($('alarms-none'), 'No alarms.');
  $('alarms-t').hidden = list.length === 0;
  const host = $('alarms');
  for (const [k, tr] of rows) {
    if (!list.some((x) => x.key === k)) { tr.remove(); rows.delete(k); }
  }
  list.forEach((x, i) => {
    let tr = rows.get(x.key);
    if (!tr) {
      tr = document.createElement('tr');
      tr.innerHTML = '<td class="sev"><span class="sq" aria-hidden="true"></span><span class="sw"></span></td><td class="tt"></td><td class="d"></td><td class="when n"></td><td class="st"></td><td><button type="button" class="btn">Acknowledge</button></td>';
      tr.querySelector('button').dataset.ack = x.key;
      rows.set(x.key, tr);
    }
    const [lamp, word] = SEV[x.severity] ?? ['', x.severity];
    // (an unacknowledged alarm's lamp flashes, a cleared one slowly; an acknowledged one is steady)
    const blink = x.state === 'new' ? ' blink' : x.state === 'cleared' ? ' blink-slow' : '';
    const cls = `sq ${lamp}${blink}`;
    const sq = tr.querySelector('.sq');
    if (sq.className !== cls) sq.className = cls;
    setText(tr.querySelector('.sw'), word);
    setText(tr.querySelector('.tt'), x.title);
    setText(tr.querySelector('.d'), x.detail);
    const when = tr.querySelector('.when');
    setText(when, `${clock(x.raised_at_unix_ms)}${x.count > 1 ? ` ×${x.count}` : ''}`);
    when.title = iso(x.raised_at_unix_ms);
    const st = tr.querySelector('.st');
    setText(st, `${STATE[x.state] ?? x.state}${x.cleared_at_unix_ms ? ` ${clock(x.cleared_at_unix_ms)}` : ''}`);
    st.title = x.cleared_at_unix_ms ? iso(x.cleared_at_unix_ms) : '';
    st.className = `st${x.state === 'acknowledged' ? ' dim' : ''}`;
    const b = tr.querySelector('button');
    b.hidden = x.state === 'acknowledged';
    b.textContent = x.state === 'cleared' ? 'Reset' : 'Acknowledge';
    b.dataset.seq = x.seq;
    b.setAttribute('aria-label', `${b.textContent} ${x.title}`);
    if (host.children[i] !== tr) host.insertBefore(tr, host.children[i] ?? null);
  });
  const n = list.length;
  $('alarms-sum').textContent = n ? [a.new && `${a.new} new`, a.cleared && `${a.cleared} cleared`, (n - (a.new ?? 0) - (a.cleared ?? 0)) && `${n - (a.new ?? 0) - (a.cleared ?? 0)} acknowledged`].filter(Boolean).join(', ') : '';
  $('st-alarms').hidden = n === 0;
  $('alarm-btn').textContent = a.new ? `${a.new} new alarm${a.new > 1 ? 's' : ''}` : `${n} alarm${n > 1 ? 's' : ''}`;
  $('ack-all').hidden = !(a.new || a.cleared);
}

async function ack(path) {
  const a = await call('POST', path);
  $('alarm-err').hidden = a.ok;
  $('alarm-err').textContent = a.ok ? '' : `Acknowledge: ${a.error}`;
  if (a.ok) alarms(a.body);
  live.tag = null;
}
$('alarms').addEventListener('click', (e) => {
  const b = e.target.closest('[data-ack]');
  if (b) ack(`/api/alarms/${encodeURIComponent(b.dataset.ack)}/ack?seq=${b.dataset.seq}`);
});
const shownSeq = () => Math.max(0, ...(lastLive?.alarms.alarms ?? []).map((x) => x.seq));
$('ack-all').addEventListener('click', () => ack(`/api/alarms/ack?through=${shownSeq()}`));
$('alarm-btn').addEventListener('click', (e) => {
  e.preventDefault();
  location.hash = 'status';
  $('alarms-box').scrollIntoView({ block: 'start' });
});

// ---------------------------------------------------------------- the event log
/** An event's row: its time (`ms`; null: none known), the UTC time in ISO 8601 on hover. */
const evRow = (ms, cls, text) => `<tr><td${ms == null ? '' : ` title="${iso(ms)}"`}>${ms == null ? '…' : clock(ms)}</td><td class="${cls}">${esc(text)}</td></tr>`;
function logPut(html) {
  $('log').insertAdjacentHTML('afterbegin', html);
  $('log-recent').insertAdjacentHTML('afterbegin', html);
  while ($('log').children.length > LOG_KEPT) $('log').lastElementChild.remove();
  while ($('log-recent').children.length > RECENT) $('log-recent').lastElementChild.remove();
}
async function events() {
  const a = await call('GET', `/api/events?since=${lastEvent}`);
  if (!a.ok) return;
  if (a.body.lost && lastEvent > 0) logPut(evRow(null, 'sev-minor', 'Events missed.'));
  for (const e of a.body.events) logPut(evRow(e.at_unix_ms, `sev-${e.level}`, e.text));
  lastEvent = a.body.last;
}

// ---------------------------------------------------------------- signing in
let signedOut = false;
let polling = false; // a turn of the loop is due
const refusedMsg = (on) => {
  $('signin-err').hidden = !on;
  $('signin-err').textContent = on ? 'The server refused this token.' : '';
};
/** Whether the sign-in page alone is shown (nothing else works without a token). */
function gate(on) {
  $('gate').hidden = !on;
  $('app').hidden = on;
  document.querySelector('.strip').hidden = on;
  document.querySelector('.top .meta').hidden = on;
  if (on) $('conn').hidden = true;
}
async function signOut(refused) {
  const first = !signedOut;
  signedOut = true;
  gate(true);
  // (the page's channel stops: the stream is the page's, not the gate's)
  viewer.close();
  $('forget-li').hidden = true;
  if (refused) refusedMsg(true);
  if (!first) return;
  $('signin-token').focus();
  const a = await call('GET', '/api/auth');
  const file = a.ok ? a.body?.token_file : null;
  $('signin-where').innerHTML = file
    ? `The token is in <code>${esc(file)}</code> on the server.`
    : 'The token is in the server\u2019s token file.';
}
onRefused(() => signOut(token() != null));
$('signin').addEventListener('submit', async (e) => {
  e.preventDefault();
  const t = $('signin-token').value.trim();
  if (!t) return;
  saveToken(t);
  $('signin-save').disabled = true;
  const a = await call('GET', '/api/live');
  $('signin-save').disabled = false;
  if (a.status === 401) {
    forgetToken();
    $('forget-li').hidden = true;
    refusedMsg(true);
    return;
  }
  signedOut = false;
  gate(false);
  $('signin-token').value = '';
  refusedMsg(false);
  $('forget-li').hidden = false;
  live.tag = null;
  devTimer = -Infinity;
  show(location.hash.slice(1));
  if (!polling) loop();
});
$('forget').addEventListener('click', (e) => {
  e.preventDefault();
  if (!confirm('Log out of this browser? You will need the API token to sign in again.')) return;
  forgetToken();
  refusedMsg(false);
  signOut(false);
});
$('forget-li').hidden = !token();

// ---------------------------------------------------------------- polling
async function tick() {
  const a = await live.poll();
  if (signedOut) return;
  const stale = performance.now() - live.at > STALE_AFTER;
  const conn = $('conn');
  if (a && !a.ok && a.status !== 304) {
    conn.hidden = false;
    conn.textContent = `Status not read: ${a.error}. Retrying.`;
  } else if (stale && live.at) {
    conn.hidden = false;
    conn.textContent = `No answer from the server since ${lastLive ? clock(lastLive.at_unix_ms) : 'the page opened'}.`;
  } else {
    conn.hidden = true;
  }
  const d = live.body;
  if (d) {
    if (d !== lastLive || stale !== wasStale) {
      wasStale = stale;
      header(d, stale);
      overview.draw(d, stale);
      alarms(d.alarms);
      lineup.onLive(d);
      viewer.onLive(d);
      lastLive = d;
    }
    if (d.events_last < lastEvent || (started && d.started_at_unix_ms !== started)) {
      // (the ids start again with the server: it restarted)
      logPut(evRow(d.at_unix_ms, 'sev-minor', 'Server restarted.'));
      lastEvent = 0;
    }
    // (what can be watched follows the plan that runs: read again when it changes)
    if (d.started_at_unix_ms !== started || d.generation !== lastGeneration) {
      lastGeneration = d.generation;
      viewer.load();
    }
    started = d.started_at_unix_ms;
    if (d.events_last > lastEvent) await events();
  }
}

let devTimer = -Infinity;
async function loop() {
  // (signed out: no polling, until a token is saved)
  polling = !signedOut;
  if (signedOut) return;
  const t = performance.now();
  await tick();
  if (t - devTimer > 2000) {
    devTimer = t;
    modulator.poll().then(() => overview.modulatorSaid(modulator.summary()));
  }
  if (signedOut) { polling = false; return; }
  setTimeout(loop, Math.max(0, LIVE_EVERY - (performance.now() - t)));
}

help.bind();
lineup.bind();
modulator.bind(() => lineup.drawPending());
viewer.bind(() => {
  overview.rebuild();
  if (lastLive) overview.draw(lastLive, wasStale);
  if (lineup.hasLineup()) lineup.draw();
});
// (no token kept: the sign-in page alone, and no request that needs one)
if (token()) {
  show(location.hash.slice(1));
  loop();
} else {
  signOut(false);
}
