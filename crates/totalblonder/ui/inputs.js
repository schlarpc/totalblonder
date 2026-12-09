// The inputs page (SPEC §13.8; the lineup's `input.KIND[]`, each by id, SPEC §13.5.2; GUIDE §5):
// every input in a table (where its stream comes from, who uses it, whether it is away), one
// input's form (#inputs/<id>), an input added by its kind and id, an input removed once no
// program, carrier or default names it, and the settings of all inputs. The changes are the
// line-up's pending changes (lineup.js): one Check, one Apply, one reload.

import { call } from './api.js';
import { esc, stateWord } from './fmt.js';
import * as L from './lineup.js';
import { q, aside } from './help.js';
import * as subtitles from './subtitles.js';

// (not taken from lineup.js: the two modules import each other, and this runs first)
const $ = (id) => document.getElementById(id);

/** Ports as the operator reads them: `5000–5009, 9000`. */
function ports(list) {
  if (list == null) return null;
  const xs = [...list].sort((a, b) => a - b);
  const out = [];
  for (let i = 0; i < xs.length; i++) {
    let j = i;
    while (j + 1 < xs.length && xs[j + 1] === xs[j] + 1) j++;
    out.push(j > i ? `${xs[i]}–${xs[j]}` : `${xs[i]}`);
    i = j;
  }
  return out.join(', ');
}

/** What the host allows an input of this kind: its ports, or its directories. */
function allowed(kind) {
  const c = L.S.config;
  if (!c) return '';
  if (kind === 'file') {
    const dirs = c.lineup?.file_dirs ?? [];
    return dirs.length
      ? `<p>The file must be inside ${dirs.map((d) => `<code>${esc(d)}</code>`).join(', ')}.</p>`
      : '<p>File inputs are not enabled on this server.</p>';
  }
  if (kind === 'udp') {
    const p = ports(c.listen?.udp_ports);
    return p == null
      ? '<h4>Ports</h4><p>Any port.</p>'
      : `<h4>Ports</h4><p>${esc(p) || 'None'}, one per input.</p>`;
  }
  return '';
}

/** The port of the host's RTMP or SRT listener (`[listen]`). */
const listenHost = () => {
  const a = L.S.config?.listen?.rtmp ?? L.S.config?.listen?.srt ?? '';
  const h = a.slice(0, a.lastIndexOf(':'));
  return h || '0.0.0.0';
};
const listenPort = (kind) => (L.S.config?.listen?.[kind] ?? '').split(':').pop();

/** Where a producer sends an RTMP or SRT input's stream, on this server; with `key`, the
 * key in its place (else the URL stops where the key goes). */
export function publishUrl(x, key = null) {
  const host = location.hostname.includes(':') ? `[${location.hostname}]` : location.hostname;
  const port = published.get(x.id)?.port ?? listenPort(x.kind);
  if (x.kind === 'rtmp') return `rtmp://${host}:${port}/${L.inValue(x, 'app') || 'live'}/${key ?? ''}`;
  if (x.kind === 'srt') {
    const pass = key ? `&passphrase=${encodeURIComponent(key)}&pbkeylen=16` : '';
    return `srt://${host}:${port}?streamid=${encodeURIComponent(x.id)}${pass}`;
  }
  return '';
}

/** GET /api/inputs/{id}/publish by input (null: being read; absent: not read yet). */
const published = new Map();

/** Forgets what was read of the inputs' keys (the line-up was read again). */
export function forget() { published.clear(); }

async function readPublished(id) {
  published.set(id, null);
  const a = await call('GET', `/api/inputs/${encodeURIComponent(id)}/publish`);
  // (a new input before its first review has no key yet: 404, said as such)
  published.set(id, a.ok ? a.body : a.status === 404 ? { none: true } : { error: a.error });
  L.draw();
}

/** What the server says of a push input's key, read once (null while it is read). */
function publishOf(x) {
  if (!published.has(x.id)) readPublished(x.id);
  return published.get(x.id);
}

/** A field to copy from: one line, read-only, the whole value selected at a click (a long one
 * scrolls inside the field, never wraps; owner, 2026-12-08: "don't let the srt and rtmp source
 * lines wrap"), and a Copy button beside it. */
const copyField = (id, v, label, cls = '') => `<span class="copyf${cls}"><input id="${esc(id)}" class="copy" readonly spellcheck="false" aria-label="${esc(label)}" value="${esc(v)}"><button type="button" class="btn" data-copy="${esc(id)}">Copy</button></span>`;

/** A push input's address with its key, as the sender takes it (null: no key yet). */
function fullUrl(x, p) {
  if (!p || p.none || p.error) return null;
  return publishUrl(x, p.key_from === 'server' ? p.key : null);
}

/** An RTMP or SRT input's publish rows: the URL with the key in it, the key, New key. A new
 * input's key is made at its first review, before Apply (owner, 2026-12-08: "Made when
 * applied" was no use to someone setting up the sender). */
function sendRows(x) {
  const p = publishOf(x);
  const lbl = (t, h) => `<span class="lbl">${t}${q(h)}</span>`;
  const help = `publish_${x.kind}`;
  if (!p) return `<div class="row">${lbl('Publish URL', help)}<span class="dim">Reading…</span></div>`;
  if (p.error) return `<div class="row">${lbl('Publish URL', help)}<span class="err">${esc(p.error)}</span></div>`;
  if (p.none) {
    return `<div class="row">${lbl('Publish URL', help)}<span class="val">Press <b>Review Changes</b> to generate this input’s ${x.kind === 'rtmp' ? 'stream key' : 'passphrase'}. The full URL then appears here, so you can set up the encoder before you apply.</span></div>`;
  }
  const what = x.kind === 'rtmp' ? 'Stream key' : 'Passphrase';
  const key = p.key_from === 'server'
    ? `${copyField(`pk-${x.id}`, p.key, what, ' k')}${x.isNew ? '' : ` <button type="button" class="btn" data-new-key="${esc(x.id)}">New key</button>`}`
    : p.key_from === 'host' ? 'Set in the server’s config file' : 'None';
  const note = x.isNew
    ? '<div class="row"><span class="lbl"></span><span class="val">Set up the encoder with this URL now. Apply keeps this key.</span></div>'
    : '';
  return `<div class="row">${lbl('Publish URL', help)}<span class="fld">${copyField(`pu-${x.id}`, fullUrl(x, p), 'Publish URL')}</span></div>
    <div class="row">${lbl(what, 'key')}<span class="fld">${key}</span></div>${note}`;
}

/** A UDP port of the host's `[listen] udp_ports` that no UDP input has (now or pending). */
export function freeUdpPort() {
  const pool = L.S.config?.listen?.udp_ports;
  if (!pool) return null;
  const taken = new Set(L.inputs().filter((x) => x.kind === 'udp' && !x.removed)
    .map((x) => Number(L.inValue(x, 'bind').split(':').pop())));
  return [...pool].sort((a, b) => a - b).find((p) => !taken.has(p)) ?? null;
}

const LABEL = { bind: 'Address', sender: 'Sender', app: 'Application', url: 'URL', max_variant_kbps: 'Max variant bitrate', path: 'Path', speed: 'Speed' };
const UNIT = { max_variant_kbps: 'Mb/s' };
const PLACEHOLDER = { bind: 'address:port', sender: 'any', app: 'live', url: 'https://…/master.m3u8', path: '/path/file.ts' };

/** The control of one of an input's fields. */
function control(x, f, id) {
  const v = L.shown(f, L.inValue(x, f));
  const ph = esc(PLACEHOLDER[f] ?? '');
  if (f === 'max_variant_kbps') return `<input id="${id}" data-f="${f}" type="number" step="0.5" min="0.5" max="100" placeholder="highest" value="${esc(v)}">`;
  if (f === 'speed') {
    // (film mode: its own speed, film's, or a ratio the file set, kept as it is)
    const choices = [['', 'Normal'], ['film', 'Film (25 to 23.976 frames/s)']];
    if (v && !choices.some(([k]) => k === v)) choices.push([v, v]);
    return `<select id="${id}" data-f="${f}">${L.plainOptions(choices, v ?? '')}</select>`;
  }
  return `<input id="${id}" data-f="${f}" spellcheck="false" placeholder="${ph}" value="${esc(v)}">`;
}

/** An input's state, every one said (a blank read as data missing; owner's walkthrough,
 * 2026-12-08): `delivering`, `away` (the fault), `unused` (no program uses it, so it does not
 * run and nothing listens for it), `starting`, `new` (not applied yet); removed by a pending
 * change, none (the row is struck through). */
export function stateOf(x, live = L.S.live) {
  if (x.removed) return '';
  if (x.isNew) return 'new';
  if (!live) return '';
  // (an input runs, and a push input's listener takes its stream, only while a program uses
  // it: on the server, not as pending changes would have it)
  const named = live.carriers.some((c) => c.programs.some((p) => p.live_input === x.id || p.standby_input === x.id));
  if (!named) return 'unused';
  const li = live.inputs.find((i) => i.id === x.id);
  if (li?.present === false) return 'away';
  if (li?.present === true) return 'delivering';
  return 'starting';
}

/** A state as the page shows it: away marked (the one fault), every other plain. */
export const stateHtml = (st) => stateWord(st, st === 'away' ? 'warn' : '');

const usedHtml = (used) => used.map((u) => (u.href ? `<a href="${esc(u.href)}">${esc(u.label)}</a>` : esc(u.label))).join(', ');

export function drawTable() {
  const host = $('inputs-table');
  if (!L.S.lineup) { host.innerHTML = '<p class="quiet">Reading the line-up…</p>'; return; }
  const pend = L.pending();
  const changed = (id, f) => pend.some((x) => x.what === 'input' && x.id === id && (x.field === f || x.field === '@added'));
  const rows = L.inputs().map((x) => {
    const main = L.MAIN_FIELD[x.kind];
    const used = L.usedBy(x.id);
    const dirty = pend.some((p) => p.what === 'input' && p.id === x.id && !p.field.startsWith('@'));
    const fid = `in-${x.id}`.replace(/[^A-Za-z0-9_-]/g, '_');
    const st = stateOf(x);
    let act;
    if (x.removed) act = `<button type="button" class="btn" data-restore="${esc(x.id)}" aria-label="Keep ${esc(x.id)}">Keep</button>`;
    else {
      const blocked = used.length > 0;
      act = `<a class="btn" href="#inputs/${encodeURIComponent(x.id)}">Edit</a>`
        + ` <button type="button" class="btn" data-remove="${esc(x.id)}" aria-label="Remove ${esc(x.id)}"${blocked ? ' disabled title="Used by a program: move its programs to another input first"' : ''}>Remove</button>`
        + ` ${L.revertBtn(x.id, x.id, dirty)}`;
    }
    // (a push input: the whole address a sender takes, its key in it; owner, 2026-12-08:
    // "just show the key! this is an admin interface")
    const url = !main && !x.removed ? fullUrl(x, publishOf(x)) : null;
    const source = !main
      ? (url ? copyField(`pt-${fid}`, url, `${x.id} publish URL`, ' f-src') : x.isNew ? '<span class="dim">key generated at review</span>' : copyField(`pt-${fid}`, publishUrl(x), `${x.id} publish URL`, ' f-src'))
      : x.removed
      ? esc(L.inOwn(x, main))
      : `<input id="${fid}" class="f-src" aria-label="${esc(x.id)} ${LABEL[main].toLowerCase()}" data-f="${main}" spellcheck="false" placeholder="${esc(PLACEHOLDER[main])}" value="${esc(L.inValue(x, main))}">`;
    return `<tr data-what="input" data-id="${esc(x.id)}"${x.removed ? ' class="is-removed"' : ''}>
      ${L.cell(x.isNew || x.removed, `<code>${esc(x.id)}</code>`)}
      ${L.cell(x.isNew || x.removed, esc(L.KIND_NAME[x.kind]))}
      ${L.cell(x.removed || changed(x.id, main), source)}
      ${L.cell(x.removed, used.length ? usedHtml(used) : '<span class="dim">none</span>', 'c-used')}
      <td>${stateHtml(st)}</td>
      <td class="c-act">${act}</td>
    </tr>`;
  }).join('');
  L.keepFocus(host, () => {
    host.innerHTML = `<table class="t inputs"><thead><tr>
      <th scope="col">Input</th><th scope="col">Kind</th><th scope="col">Source</th><th scope="col">Used by</th><th scope="col">State</th><th scope="col"><span class="vh">Actions</span></th>
      </tr></thead><tbody>${rows || '<tr><td colspan="6">No inputs.</td></tr>'}</tbody></table>`;
  });
  drawAll();
}

/** The settings of every input: where they are decoded, how their time is matched, and SRT's
 * receive buffer (shown while an SRT input exists or it is set). */
function drawAll() {
  const host = $('inputs-all-rows');
  const pend = L.pending();
  const ch = (f) => pend.find((x) => x.what === 'inputs' && x.field === f);
  const v = (f) => (L.S.drafts.has(`@${f}`) ? L.S.drafts.get(`@${f}`) : L.S.lineup?.input?.[f] ?? '');
  // (a plant-wide setting inherits from nothing: each value once, the one in force chosen;
  // until 2026-12-08 an empty "GPU" stood before GPU and CPU, the first one twice)
  const row = (f, label, choices) => L.formRow(ch(f), f, label,
    `<select id="pf-${f}" data-f="${f}">${L.plainOptions(choices, v(f) || L.INPUT_DEFAULT[f])}</select>`);
  const srt = L.inputs().some((x) => x.kind === 'srt' && !x.removed) || v('srt_buffer_ms') !== '';
  L.keepFocus(host, () => {
    host.innerHTML = row('decode', 'Decode', [['gpu', 'GPU'], ['cpu', 'CPU']])
      + row('clock', 'Clock', [['follow', 'Follow'], ['lock', 'Lock']])
      + (srt ? L.formRow(ch('srt_buffer_ms'), 'srt_buffer_ms', 'SRT latency',
        `<input id="pf-srt_buffer_ms" data-f="srt_buffer_ms" type="number" step="1" min="20" max="5000" placeholder="${L.INPUT_DEFAULT.srt_buffer_ms}" value="${esc(v('srt_buffer_ms'))}">`, 'ms') : '');
  });
}

/** One input's settings: its id and kind, where its stream comes from, who uses it. */
export function formHtml(x) {
  const pend = L.pending();
  const ch = (f) => pend.find((p) => p.what === 'input' && p.id === x.id && p.field === f);
  const used = L.usedBy(x.id);
  const st = stateOf(x);
  const fields = L.INPUT_FIELDS[x.kind].map((f) => {
    if (f === 'subtitles') {
      // (a list: its own rows, each file's path as the input's own path is given)
      if (x.removed) return '';
      return `<div class="rows${ch(f) ? ' is-changed' : ''}">${subtitles.editor(L.inValue(x, f))}</div>`;
    }
    const label = LABEL[f];
    const c = x.removed ? `<span>${esc(L.inOwn(x, f) || '—')}</span>` : control(x, f, `pf-${f}`);
    return L.formRow(ch(f), f, label, c, UNIT[f] ?? '');
  }).join('');
  // (what the page cannot change here, said where the person looks for it: help names only
  // controls this page has; owner, 2026-12-08, on a Remove entry beside no Remove button)
  const intro = `<p>The ID and kind are set when the input is added. To change them, add a new input and move its programs to it.</p>${allowed(x.kind)}<p>Press <b>?</b> beside a field for its help.</p>`;
  return `<div class="form">
      <div class="fields">
        <div class="sec"><h3>Identity</h3><div class="rows">
          <div class="row${x.isNew || x.removed ? ' is-changed' : ''}"><span class="lbl">Input ID</span><code>${esc(x.id)}</code>${x.isNew ? '<span class="was">new</span>' : x.removed ? '<span class="was">removed</span>' : ''}</div>
          <div class="row"><span class="lbl">Kind</span><span>${esc(L.KIND_NAME[x.kind])}</span></div>
          ${st ? `<div class="row"><span class="lbl">State</span>${stateHtml(st)}</div>` : ''}
        </div></div>
        <div class="sec"><h3>Source</h3><div class="rows">${L.MAIN_FIELD[x.kind] ? '' : sendRows(x)}${fields}</div></div>
        <div class="sec"><h3>Used by</h3><div class="rows"><div class="row">${used.length ? usedHtml(used) : '<span class="dim">No program uses it.</span>'}</div></div></div>
      </div>
      ${aside(intro)}
    </div>`;
}

/** Draws input `x`'s form. */
export function drawForm(x) {
  const host = $('lineup-form');
  $('lineup-crumb').innerHTML = `<a href="#inputs">Inputs</a> › ${esc(x.id)}`;
  host.dataset.what = 'input';
  host.dataset.id = x.id;
  L.keepFocus(host, () => {
    host.innerHTML = formHtml(x);
  });
}

/** The inputs' state, between redraws. */
export function updateNow() {
  $('inputs-table').querySelectorAll('tr[data-id]').forEach((tr) => {
    const x = L.inputs().find((i) => i.id === tr.dataset.id);
    const td = tr.children[4];
    const st = x ? stateOf(x) : '';
    const html = stateHtml(st);
    if (td && td.innerHTML !== html) td.innerHTML = html;
  });
}

/** Makes a new key for an input (POST /api/inputs/{id}/key: a reload), after asking. */
async function newKey(id) {
  if (!confirm(`Make a new key for ${id}? A sender still using the old key is disconnected.`)) return;
  const a = await call('POST', `/api/inputs/${encodeURIComponent(id)}/key`);
  // (its answer is a reload's, as POST /api/reload gives it: the report itself, or an error)
  const rep = a.body?.result ? { status: a.status, body: { report: a.body }, error: a.error } : a;
  L.report(rep, 'New key');
  published.delete(id);
  L.draw();
}

/** Copies a field's value: the clipboard where the page may use it (a secure page), else the
 * selection and the browser's copy. */
async function copy(id) {
  const el = document.getElementById(id);
  if (!el) return;
  el.focus();
  el.select();
  try {
    if (navigator.clipboard && window.isSecureContext) await navigator.clipboard.writeText(el.value);
    else document.execCommand('copy');
  } catch { /* selected: the person copies it */ }
}

export function bind() {
  $('page-lineup').addEventListener('click', (e) => {
    const b = e.target.closest('[data-new-key]');
    if (b) newKey(b.dataset.newKey);
    const c = e.target.closest('[data-copy]');
    if (c) copy(c.dataset.copy);
  });
  // (a field to copy from is selected whole at a click)
  $('page-lineup').addEventListener('focusin', (e) => {
    if (e.target.classList?.contains('copy')) e.target.select();
  });
  const kind = $('ai-kind');
  kind.innerHTML = L.KINDS.map((k) => L.opt(k, 'udp', L.KIND_NAME[k])).join('');
  $('ai-form').addEventListener('submit', (e) => {
    e.preventDefault();
    const err = L.addInput(kind.value, $('ai-id').value);
    $('ai-err').hidden = !err;
    $('ai-err').textContent = err ?? '';
    if (err) return;
    const id = $('ai-id').value.trim();
    // (a new UDP input: the first port of the host's list that no UDP input has)
    const port = kind.value === 'udp' ? freeUdpPort() : null;
    // (on the address the host's RTMP and SRT listeners have, 0.0.0.0 by default: a host
    // that listens on one address only takes UDP inputs there too)
    if (port != null) L.S.drafts.set(L.ik(id, 'bind'), `${listenHost()}:${port}`);
    $('ai-id').value = '';
    location.hash = `inputs/${encodeURIComponent(id)}`;
  });
}
