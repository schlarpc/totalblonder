// The inputs page (SPEC §13.8; the lineup's `input.KIND[]`, each by id, SPEC §13.5.2; GUIDE §5):
// every input in a table (where its stream comes from, who uses it, whether it is away), one
// input's form (#inputs/<id>), an input added by its kind and id, an input removed once no
// program, carrier or default names it, and the settings of all inputs. The changes are the
// line-up's pending changes (lineup.js): one Check, one Apply, one reload.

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
const listenPort = (kind) => (L.S.config?.listen?.[kind] ?? '').split(':').pop();

/** Where a producer sends an RTMP or SRT input's stream, on this server (the key aside). */
export function publishUrl(x) {
  const host = location.hostname.includes(':') ? `[${location.hostname}]` : location.hostname;
  if (x.kind === 'rtmp') return `rtmp://${host}:${listenPort('rtmp')}/${L.inValue(x, 'app') || 'live'}/`;
  if (x.kind === 'srt') return `srt://${host}:${listenPort('srt')}?streamid=${encodeURIComponent(x.id)}`;
  return '';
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
  if (f === 'max_variant_kbps') return `<input id="${id}" data-f="${f}" type="number" step="0.5" min="0" placeholder="highest" value="${esc(v)}">`;
  return `<input id="${id}" data-f="${f}" spellcheck="false" placeholder="${ph}" value="${esc(v)}">`;
}

/** An input's state, said only when it is not normal: away, or removed by a pending change. */
function stateOf(x) {
  if (x.removed || x.isNew) return '';
  const li = L.S.live?.inputs.find((i) => i.id === x.id);
  return li?.present === false ? 'away' : '';
}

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
    const source = !main
      ? `<code>${esc(publishUrl(x))}</code>`
      : x.removed
      ? esc(L.inOwn(x, main))
      : `<input id="${fid}" class="f-src" aria-label="${esc(x.id)} ${LABEL[main].toLowerCase()}" data-f="${main}" spellcheck="false" placeholder="${esc(PLACEHOLDER[main])}" value="${esc(L.inValue(x, main))}">`;
    return `<tr data-what="input" data-id="${esc(x.id)}"${x.removed ? ' class="is-removed"' : ''}>
      ${L.cell(x.isNew || x.removed, `<code>${esc(x.id)}</code>`)}
      ${L.cell(x.isNew || x.removed, esc(L.KIND_NAME[x.kind]))}
      ${L.cell(x.removed || changed(x.id, main), source)}
      ${L.cell(x.removed, used.length ? usedHtml(used) : '<span class="dim">none</span>', 'c-used')}
      <td>${st ? `<span class="is-warn">${st}</span>` : ''}</td>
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
    srt: '<h4>Where to send</h4><p>The server\u2019s one SRT listener, with this input\u2019s id as the stream id. One caller at a time; a new one replaces it.</p><h4>Passphrase</h4><p>Set in the host\u2019s configuration (<code>[input_secrets]</code>), never here. The SRT latency of every SRT input is under All inputs.</p>',
    rtmp: '<h4>Where to publish</h4><p>The server\u2019s one RTMP listener: <code>rtmp://HOST:PORT/APP/KEY</code>. Inputs are told apart by application and key.</p><h4>Stream key</h4><p>Set in the host\u2019s configuration (<code>[input_secrets]</code>), never here.</p>',
    hls: '<h4>URL</h4><p>A multivariant or media playlist. The server fetches it from this host.</p><h4>Max variant</h4><p>The highest variant taken. Empty: the highest there is.</p>',
    file: '<h4>Path</h4><p>An MPEG-TS file, played in a loop at its own pace.</p>',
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
          ${st ? `<div class="row"><span class="lbl">State</span><span class="is-warn">${st}</span></div>` : ''}
        </div></div>
        <div class="sec"><h3>Source</h3><div class="rows">${L.MAIN_FIELD[x.kind] ? '' : `<div class="row"><span class="lbl">Send to</span><code>${esc(publishUrl(x))}</code></div>`}${fields}</div></div>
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
    const html = st ? `<span class="is-warn">${st}</span>` : '';
    if (td && td.innerHTML !== html) td.innerHTML = html;
  });
}

export function bind() {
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
    if (port != null) L.S.drafts.set(L.ik(id, 'bind'), `0.0.0.0:${port}`);
    $('ai-id').value = '';
    location.hash = `inputs/${encodeURIComponent(id)}`;
  });
}
