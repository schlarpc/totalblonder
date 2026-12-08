// The inputs page (SPEC §13.8; the lineup's `input.KIND[]`, each by id, SPEC §13.5.2; GUIDE §5):
// every input in a table (where its stream comes from, who uses it, whether it is away), one
// input's form (#inputs/<id>), an input added by its kind and id, an input removed once no
// program, carrier or default names it, and the settings of all inputs. The changes are the
// line-up's pending changes (lineup.js): one Check, one Apply, one reload.

import { call } from './api.js';
import { esc } from './fmt.js';
import * as L from './lineup.js';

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
      : '<p>This host names no directory for files, so a file input is refused.</p>';
  }
  if (kind === 'udp') {
    const p = ports(c.listen?.udp_ports);
    return p == null
      ? '<p>This host lets a UDP input take any port.</p>'
      : `<p>A UDP input takes a port of its own among ${esc(p) || 'none'}. Another port is opened in the host's configuration, not here.</p>`;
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
  published.set(id, a.ok ? a.body : { error: a.error });
  L.draw();
}

/** An RTMP or SRT input's "Send to" and key rows, from what the server says of it. */
function sendRows(x) {
  if (x.isNew) return '<div class="row"><span class="lbl">Send to</span><span class="dim">Apply first: the server makes its key then.</span></div>';
  if (!published.has(x.id)) readPublished(x.id);
  const p = published.get(x.id);
  if (!p) return '<div class="row"><span class="lbl">Send to</span><span class="dim">Reading…</span></div>';
  if (p.error) return `<div class="row"><span class="lbl">Send to</span><span class="err">${esc(p.error)}</span></div>`;
  const what = x.kind === 'rtmp' ? 'Stream key' : 'Passphrase';
  const key = p.key_from === 'server'
    ? `<code>${esc(p.key)}</code> <button type="button" class="btn" id="new-key" data-new-key="${esc(x.id)}">New key</button>`
    : p.key_from === 'host' ? 'Set in the host\u2019s configuration' : 'None';
  return `<div class="row"><span class="lbl">Send to</span><code class="url">${esc(publishUrl(x, p.key_from === 'server' ? p.key : null))}</code></div>
    <div class="row"><span class="lbl">${what}</span><span>${key}</span></div>`;
}

/** A UDP port of the host's `[listen] udp_ports` that no UDP input has (now or pending). */
export function freeUdpPort() {
  const pool = L.S.config?.listen?.udp_ports;
  if (!pool) return null;
  const taken = new Set(L.inputs().filter((x) => x.kind === 'udp' && !x.removed)
    .map((x) => Number(L.inValue(x, 'bind').split(':').pop())));
  return [...pool].sort((a, b) => a - b).find((p) => !taken.has(p)) ?? null;
}

const LABEL = { bind: 'Address', sender: 'Sender', app: 'Application', url: 'URL', max_variant_kbps: 'Max variant', path: 'Path' };
const UNIT = { max_variant_kbps: 'Mb/s' };
const PLACEHOLDER = { bind: 'address:port', sender: 'any', app: 'live', url: 'https://…/master.m3u8', path: '/path/file.ts' };

/** The control of one of an input's fields. */
function control(x, f, id) {
  const v = L.shown(f, L.inValue(x, f));
  const ph = esc(PLACEHOLDER[f] ?? '');
  if (f === 'max_variant_kbps') return `<input id="${id}" data-f="${f}" type="number" step="0.5" min="0.5" max="100" placeholder="highest" value="${esc(v)}">`;
  return `<input id="${id}" data-f="${f}" spellcheck="false" placeholder="${ph}" value="${esc(v)}">`;
}

/** An input's state, said only when it is not normal: away, or removed by a pending change. */
function stateOf(x) {
  if (x.removed || x.isNew) return '';
  const li = L.S.live?.inputs.find((i) => i.id === x.id);
  if (li?.present === false) return 'away';
  // (an input runs, and a push input's listener takes its stream, only while a program uses
  // it: on the server, not as pending changes would have it)
  const named = L.S.live?.carriers.some((c) => c.programs.some((p) => p.live_input === x.id || p.standby_input === x.id));
  if (L.S.live && !named && x.kind !== 'hls' && x.kind !== 'file') return 'not listening';
  return '';
}

/** A state as the page marks it: away is a fault, not listening a note. */
const stateHtml = (st) => (!st ? '' : st === 'away' ? `<span class="is-warn">${st}</span>` : `<span class="dim" title="No program uses it on the server: a producer is refused until one does">${st}</span>`);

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
      act = `<a href="#inputs/${encodeURIComponent(x.id)}">Edit</a>`
        + ` <button type="button" class="btn" data-remove="${esc(x.id)}" aria-label="Remove ${esc(x.id)}"${blocked ? ' disabled title="In use: change what uses it first"' : ''}>Remove</button>`
        + (dirty ? ` <button type="button" class="btn" data-revert="${esc(x.id)}" aria-label="Revert ${esc(x.id)}">Revert</button>` : '');
    }
    // (the key stays on the input's own page; the list says where it is)
    const source = !main
      ? `<code>${esc(publishUrl(x))}</code>${x.kind === 'rtmp' ? ' <span class="dim">+ its stream key (Edit)</span>' : x.kind === 'srt' ? ' <span class="dim">+ its passphrase, if any (Edit)</span>' : ''}`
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

/** The settings of every input: where they are decoded, how their time is matched. */
function drawAll() {
  const host = $('inputs-all-rows');
  const pend = L.pending();
  const ch = (f) => pend.find((x) => x.what === 'inputs' && x.field === f);
  const v = (f) => (L.S.drafts.has(`@${f}`) ? L.S.drafts.get(`@${f}`) : L.S.lineup?.input?.[f] ?? '');
  const row = (f, label, choices) => L.formRow(ch(f), f, label,
    `<select id="pf-${f}" data-f="${f}">${L.opt('', v(f), `Default (${L.INPUT_DEFAULT[f]})`)}${choices.map(([c, t]) => L.opt(c, v(f), t)).join('')}</select>`);
  L.keepFocus(host, () => {
    host.innerHTML = row('decode', 'Decode', [['gpu', 'gpu (the card first)'], ['cpu', 'cpu']])
      + row('clock', 'Clock', [['follow', 'follow'], ['lock', 'lock']])
      + L.formRow(ch('srt_buffer_ms'), 'srt_buffer_ms', 'SRT latency',
        `<input id="pf-srt_buffer_ms" data-f="srt_buffer_ms" type="number" step="1" min="20" max="5000" placeholder="${L.INPUT_DEFAULT.srt_buffer_ms}" value="${esc(v('srt_buffer_ms'))}">`, 'ms');
  });
}

/** One input's settings: its id and kind, where its stream comes from, who uses it. */
export function drawForm(x) {
  const host = $('lineup-form');
  const pend = L.pending();
  const ch = (f) => pend.find((p) => p.what === 'input' && p.id === x.id && p.field === f);
  const used = L.usedBy(x.id);
  const st = stateOf(x);
  const fields = L.INPUT_FIELDS[x.kind].map((f) => {
    const label = LABEL[f];
    const c = x.removed ? `<span>${esc(L.inOwn(x, f) || '—')}</span>` : control(x, f, `pf-${f}`);
    return L.formRow(ch(f), f, label, c, UNIT[f] ?? '');
  }).join('');
  const help = {
    udp: '<h4>Address</h4><p>The address and port it listens on, as <code>0.0.0.0:5004</code>; a multicast group joins it. Each UDP input has a port of its own.</p><h4>Sender</h4><p>Takes datagrams from this address only. Empty: from any.</p>',
    srt: '<h4>Send to</h4><p>The server\u2019s one SRT listener, with this input\u2019s id as the stream id. One caller at a time; a new one replaces it.</p><h4>Passphrase</h4><p>Made by the server when the input is added. New key makes another: the caller with the old one is cut off. A passphrase in the host\u2019s configuration (<code>[input_secrets]</code>) wins. The SRT latency of every SRT input is under All inputs.</p>',
    rtmp: '<h4>Send to</h4><p>The server\u2019s one RTMP listener: <code>rtmp://HOST:PORT/APP/KEY</code>. In OBS: the server is the URL up to the application, the stream key the rest.</p><h4>Stream key</h4><p>Made by the server when the input is added. New key makes another: the publisher with the old one is cut off. A key in the host\u2019s configuration (<code>[input_secrets]</code>) wins.</p>',
    hls: '<h4>URL</h4><p>A multivariant or media playlist. The server fetches it from this host.</p><h4>Max variant</h4><p>The highest variant taken. Empty: the highest there is.</p>',
    file: '<h4>Path</h4><p>An MPEG-TS, Matroska or MP4 file, played in a loop at its own pace.</p>',
  }[x.kind];
  $('lineup-crumb').innerHTML = `<a href="#inputs">Inputs</a> › ${esc(x.id)}`;
  host.dataset.what = 'input';
  host.dataset.id = x.id;
  L.keepFocus(host, () => {
    host.innerHTML = `<div class="form">
      <div class="fields">
        <div class="sec"><h3>Identity</h3><div class="rows">
          <div class="row${x.isNew || x.removed ? ' is-changed' : ''}"><span class="lbl">Input id</span><code>${esc(x.id)}</code>${x.isNew ? '<span class="was">new</span>' : x.removed ? '<span class="was">removed</span>' : ''}</div>
          <div class="row"><span class="lbl">Kind</span><span>${esc(L.KIND_NAME[x.kind])}</span></div>
          ${st ? `<div class="row"><span class="lbl">State</span>${stateHtml(st)}${st === 'not listening' ? ' <span class="dim">(until a program uses it: a producer is refused now)</span>' : ''}</div>` : ''}
        </div></div>
        <div class="sec"><h3>Source</h3><div class="rows">${L.MAIN_FIELD[x.kind] ? '' : sendRows(x)}${fields}</div></div>
        <div class="sec"><h3>Used by</h3><div class="rows"><div class="row">${used.length ? usedHtml(used) : '<span class="dim">No program uses it.</span>'}</div></div></div>
      </div>
      <aside class="help" aria-label="Help">
        ${help}
        ${allowed(x.kind)}
        <h4>Id and kind</h4><p>They do not change. Add an input with the new one, point its programs at it, and remove this one, in the same changes.</p>
        <h4>Remove</h4><p>Only once nothing uses it: point its programs elsewhere first.</p>
      </aside>
    </div>`;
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
  if (!confirm(`Make a new key for ${id}? Whoever sends with the old one is cut off.`)) return;
  const a = await call('POST', `/api/inputs/${encodeURIComponent(id)}/key`);
  // (its answer is a reload's, as POST /api/reload gives it: the report itself, or an error)
  const rep = a.body?.result ? { status: a.status, body: { report: a.body }, error: a.error } : a;
  L.report(rep, 'New key');
  published.delete(id);
  L.draw();
}

export function bind() {
  $('lineup-form').addEventListener('click', (e) => {
    const b = e.target.closest('[data-new-key]');
    if (b) newKey(b.dataset.newKey);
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
