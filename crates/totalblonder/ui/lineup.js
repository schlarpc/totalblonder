// The line-up editor (SPEC §13.5): the programs from GET /api/lineup, edits staged as pending
// changes, Check (a dry run of one JSON Patch), Apply (the same patch with If-Match, a reload
// in steps followed through /api/reloads/{id}), Cancel Changes. Shown as a table of every program,
// or as one program's form (#lineup/<id>). Force (POST /api/program/{id}/source)
// acts at once: it is not part of the line-up file.

import { call, seg, quoted } from './api.js';
import { esc, clock } from './fmt.js';
import * as viewer from './viewer.js';

const $ = (id) => document.getElementById(id);

/** The fields a row edits: where each is in a program's table, and how it is shown. */
const FIELDS = ['virtual_channel', 'short_name', 'carrier', 'format', 'max_kbps', 'live_input', 'standby_input'];
const VIDEO = { format: 'format', max_kbps: 'max_kbps' };
const FORMATS = ['1080i', '1080p', '720p', '480i'];

const S = {
  lineup: null,   // GET /api/lineup's body
  etag: null,     // its ETag (the If-Match of Apply)
  generation: null, // the server's start and the generation it was read at (`started:generation`)
  drafts: new Map(), // "program|field" → value ('' = not set at the program)
  checked: null,  // the pending changes' signature the last Check planned
  busy: false,
  live: null,
  changedUnder: false,
};

/** The server's run and configuration generation, as one value: either changing means re-read. */
const runOf = (live) => `${live.started_at_unix_ms}:${live.generation}`;

const programs = () => {
  const out = [];
  for (const c of S.lineup?.carrier ?? []) {
    for (const p of c.program ?? []) out.push({ c, p });
  }
  return out.sort((a, b) => a.c.id - b.c.id || a.p.number - b.p.number);
};

/** A program's own value of a field ('' when it does not set it). */
function own(c, p, f) {
  if (f === 'carrier') return String(c.id);
  if (VIDEO[f]) return p.video?.[VIDEO[f]] != null ? String(p.video[VIDEO[f]]) : '';
  return p[f] != null ? String(p[f]) : '';
}
const liveProgram = (id) => S.live?.carriers.flatMap((c) => c.programs).find((p) => p.id === id);
/** A program's Watch control, by where it is on the air now (not where a change puts it). */
const watchOf = (id) => {
  const c = S.live?.carriers.find((k) => k.programs.some((p) => p.id === id));
  const p = c?.programs.find((x) => x.id === id);
  return p ? viewer.button(p.id, `${p.virtual_channel} ${p.short_name}`) : '';
};
/** What a program gets when it does not set the field (from the plan that runs). */
function inherited(id, f) {
  const lp = liveProgram(id);
  if (!lp) return '';
  if (f === 'format') return lp.formats[0];
  if (f === 'max_kbps') return String(Math.round(lp.max_bps / 1000));
  if (f === 'standby_input') return lp.standby_input ?? 'none';
  return '';
}
const value = (c, p, f) => (S.drafts.has(`${p.id}|${f}`) ? S.drafts.get(`${p.id}|${f}`) : own(c, p, f));

/** The pending changes: each field whose draft differs from the program's own value. */
export function pending() {
  const out = [];
  for (const { c, p } of programs()) {
    for (const f of FIELDS) {
      const k = `${p.id}|${f}`;
      if (!S.drafts.has(k)) continue;
      const from = own(c, p, f);
      const to = S.drafts.get(k);
      if (to !== from) out.push({ id: p.id, carrier: c.id, field: f, from, to });
    }
  }
  if (S.drafts.has('@mode')) {
    const from = S.lineup?.modulator_plan?.mode ?? '';
    const to = S.drafts.get('@mode');
    if (to !== from) out.push({ id: null, carrier: null, field: 'mode', from, to });
  }
  return out;
}
const signature = () => JSON.stringify(pending().map((x) => [x.id, x.field, x.to]));

/** The pending changes as one JSON Patch over the lineup (RFC 6902; SPEC §13.5.2). */
export function patch() {
  const ops = [];
  const notes = [];
  const byProgram = new Map();
  for (const x of pending()) {
    if (x.field === 'mode') {
      const has = S.lineup?.modulator_plan?.mode != null;
      ops.push({ op: has ? 'replace' : 'add', path: '/modulator_plan/mode', value: x.to });
      continue;
    }
    if (!byProgram.has(x.id)) byProgram.set(x.id, []);
    byProgram.get(x.id).push(x);
  }
  for (const [id, xs] of byProgram) {
    const { c, p } = programs().find((e) => e.p.id === id);
    const base = `/carrier/${seg(c.id)}/program/${seg(id)}`;
    const video = xs.filter((x) => VIDEO[x.field]);
    for (const x of xs.filter((x) => !VIDEO[x.field] && x.field !== 'carrier')) {
      if (x.to === '') ops.push({ op: 'remove', path: `${base}/${x.field}` });
      else ops.push({ op: x.from === '' ? 'add' : 'replace', path: `${base}/${x.field}`, value: x.to });
    }
    const typed = (x) => (x.field === 'max_kbps' ? Number(x.to) : x.to);
    if (video.length && !p.video) {
      const v = {};
      for (const x of video) if (x.to !== '') v[VIDEO[x.field]] = typed(x);
      if (Object.keys(v).length) ops.push({ op: 'add', path: `${base}/video`, value: v });
    } else {
      for (const x of video) {
        const path = `${base}/video/${VIDEO[x.field]}`;
        if (x.to === '') ops.push({ op: 'remove', path });
        else ops.push({ op: x.from === '' ? 'add' : 'replace', path, value: typed(x) });
      }
    }
    const move = xs.find((x) => x.field === 'carrier');
    if (move) {
      const to = `/carrier/${seg(move.to)}/program/${seg(id)}`;
      ops.push({ op: 'move', from: base, path: to });
      const target = S.lineup.carrier.find((k) => String(k.id) === move.to);
      const taken = new Set((target?.program ?? []).map((q) => q.number));
      if (taken.has(p.number)) {
        let n = 1;
        while (taken.has(n)) n++;
        ops.push({ op: 'replace', path: `${to}/number`, value: n });
        notes.push(`${id} takes program number ${n} on carrier ${move.to} (its ${p.number} is taken there)`);
      }
    }
  }
  return { ops, notes };
}

// ------------------------------------------------------------------ reading the lineup

export async function load() {
  const a = await call('GET', '/api/lineup');
  if (!a.ok) { showErr(`GET /api/lineup: ${a.error}`); return; }
  S.lineup = a.body;
  S.etag = a.headers.get('ETag');
  S.generation = S.live ? runOf(S.live) : null;
  S.changedUnder = false;
  showErr(null);
  draw();
}

function showErr(text) {
  const e = $('lineup-err');
  e.hidden = !text;
  e.textContent = text ?? '';
}

/** A new live document: the source column, and whether the lineup changed underneath. */
export function onLive(live) {
  const before = JSON.stringify(S.live?.inputs.map((i) => i.id) ?? null);
  S.live = live;
  if (!S.lineup) return;
  // (the selects' options and the inherited values come from the live document)
  if (JSON.stringify(live.inputs.map((i) => i.id)) !== before) draw();
  // (read before the first live document: it is that one's)
  if (S.generation == null) S.generation = runOf(live);
  if (runOf(live) !== S.generation) {
    if (pending().length === 0 && !S.busy) { load(); return; }
    if (!S.changedUnder) {
      S.changedUnder = true;
      showErr('The line-up changed since it was read here (a change elsewhere, or the server restarted). Apply will be refused. Re-read keeps your changes; then check again.');
      drawActions();
    }
  }
  updateNow();
}

// ------------------------------------------------------------------ drawing

const opt = (v, cur, label = v) => `<option value="${esc(v)}"${String(v) === String(cur) ? ' selected' : ''}>${esc(label)}</option>`;

/** A field's value as it is shown and typed: rates in Mb/s (the line-up keeps kbit/s). */
const shown = (f, v) => (f === 'max_kbps' && v !== '' && v != null ? String(Number(v) / 1000) : v);
/** What a typed value is in the line-up. */
const typed = (f, v) => {
  const t = v.trim();
  if (f !== 'max_kbps' || t === '' || !Number.isFinite(Number(t))) return t;
  return String(Math.round(Number(t) * 1000));
};

function cell(changed, html) {
  return `<td class="${changed ? 'is-changed' : ''}">${html}</td>`;
}

/** The program a form shows (by id), or null for the table. */
let view = null;

/** Shows the table (`id` null) or one program's form; reads the line-up the first time. */
export function open(id) {
  view = id;
  if (!S.lineup) { load(); return; }
  draw();
}

export function draw() {
  const form = view != null && S.lineup ? programs().find((e) => e.p.id === view) : null;
  $('lineup-list').hidden = !!form;
  $('lineup-form').hidden = !form;
  $('lineup-crumb').hidden = !form;
  $('h-lineup').textContent = form ? `Program ${programLabel(form.p.id)}` : 'Line-up';
  if (form) drawForm(form.c, form.p); else drawTable();
  drawPending();
}

function drawTable() {
  const host = $('lineup-table');
  if (!S.lineup) { host.innerHTML = '<p class="quiet">Reading the line-up…</p>'; return; }
  const focus = document.activeElement && host.contains(document.activeElement) ? document.activeElement.id : null;
  const pend = pending();
  const isChanged = (id, f) => pend.some((x) => x.id === id && x.field === f);
  const inputs = S.live?.inputs ?? [];
  const inputOpts = (cur, none) => opt('', cur, none) + inputs.map((i) => opt(i.id, cur, `${i.id} (${i.kind})`)).join('');
  const carriers = S.lineup.carrier ?? [];
  const rows = programs().map(({ c, p }) => {
    const id = p.id;
    const v = (f) => shown(f, value(c, p, f));
    const dirty = pend.some((x) => x.id === id);
    const fid = (f) => `f-${f}-${id}`.replace(/[^A-Za-z0-9_-]/g, '_');
    const inh = (f) => shown(f, inherited(id, f));
    const lp = liveProgram(id);
    return `<tr data-id="${esc(id)}">
      ${cell(isChanged(id, 'virtual_channel'), `<input id="${fid('vc')}" class="f-vc" aria-label="${esc(id)} virtual channel" value="${esc(v('virtual_channel'))}" data-f="virtual_channel">`)}
      ${cell(isChanged(id, 'short_name'), `<input id="${fid('sn')}" class="f-sn" aria-label="${esc(id)} short name" value="${esc(v('short_name'))}" data-f="short_name" maxlength="7">`)}
      ${cell(isChanged(id, 'carrier'), `<select id="${fid('ca')}" aria-label="${esc(id)} carrier" data-f="carrier">${carriers.map((k) => opt(k.id, value(c, p, 'carrier'), String(k.id))).join('')}</select>`)}
      ${cell(isChanged(id, 'format'), `<select id="${fid('fm')}" aria-label="${esc(id)} format" data-f="format">${opt('', v('format'), `Default (${inh('format')})`)}${FORMATS.map((f) => opt(f, v('format'))).join('')}</select>`)}
      ${cell(isChanged(id, 'max_kbps'), `<input id="${fid('mk')}" aria-label="${esc(id)} max rate, Mb/s" type="number" step="0.5" min="0" placeholder="${esc(inh('max_kbps'))}" value="${esc(v('max_kbps'))}" data-f="max_kbps" class="f-num">`)}
      ${cell(isChanged(id, 'live_input'), `<select id="${fid('li')}" aria-label="${esc(id)} live input" data-f="live_input">${inputOpts(v('live_input'), 'None')}</select>`)}
      ${cell(isChanged(id, 'standby_input'), `<select id="${fid('si')}" aria-label="${esc(id)} standby input" data-f="standby_input">${inputOpts(v('standby_input'), `Default (${inh('standby_input')})`)}</select>`)}
      <td class="c-now"><span class="src ${lp?.source === 'slate' ? 'is-bad' : 'is-warn'}">${esc(nowWord(lp))}</span></td>
      <td><select id="${fid('fo')}" class="f-force" aria-label="${esc(id)} force source (acts now)" data-force="${esc(id)}">${['auto', 'standby', 'slate'].map((f) => opt(f, lp?.forced ?? 'auto')).join('')}</select></td>
      <td class="c-act"><a href="#lineup/${encodeURIComponent(id)}">Edit</a> ${watchOf(id)}${dirty ? ` <button type="button" class="btn" data-revert="${esc(id)}" aria-label="Revert ${esc(id)}">Revert</button>` : ''}</td>
    </tr>`;
  }).join('');
  host.innerHTML = `<table class="t lineup"><thead><tr>
    <th scope="col">Channel</th><th scope="col">Name</th><th scope="col">Carrier</th><th scope="col">Format</th><th scope="col">Max Mb/s</th><th scope="col">Live input</th><th scope="col">Standby</th><th scope="col">On air</th><th scope="col">Force</th><th scope="col"><span class="vh">Actions</span></th>
    </tr></thead><tbody>${rows || '<tr><td colspan="10">No programs.</td></tr>'}</tbody></table>`;
  if (focus) document.getElementById(focus)?.focus();
}

/** One program's settings, WRT-style: sections with their labels, a help column. */
function drawForm(c, p) {
  const host = $('lineup-form');
  const focus = document.activeElement && host.contains(document.activeElement) ? document.activeElement.id : null;
  const id = p.id;
  const pend = pending();
  const ch = (f) => pend.find((x) => x.id === id && x.field === f);
  const v = (f) => shown(f, value(c, p, f));
  const inh = (f) => shown(f, inherited(id, f));
  const inputs = S.live?.inputs ?? [];
  const inputOpts = (cur, none) => opt('', cur, none) + inputs.map((i) => opt(i.id, cur, `${i.id} (${i.kind})`)).join('');
  const carriers = S.lineup.carrier ?? [];
  const was = (f) => {
    const x = ch(f);
    return x ? `<span class="was">was ${esc(showValue(x, x.from))}</span>` : '';
  };
  const row = (f, label, control, unit = '') => `<div class="row${ch(f) ? ' is-changed' : ''}"><label for="pf-${f}">${label}</label>${control}${unit ? `<span class="unit">${unit}</span>` : ''}${was(f)}</div>`;
  $('lineup-crumb').innerHTML = `<a href="#lineup">Line-up</a> › Carrier ${esc(c.id)} › ${esc(p.virtual_channel ?? id)}`;
  host.dataset.id = id;
  host.innerHTML = `<div class="form">
    <div class="fields">
      <div class="sec"><h3>Identity</h3><div class="rows">
        ${row('virtual_channel', 'Virtual channel', `<input id="pf-virtual_channel" data-f="virtual_channel" value="${esc(v('virtual_channel'))}">`)}
        ${row('short_name', 'Short name', `<input id="pf-short_name" data-f="short_name" maxlength="7" value="${esc(v('short_name'))}">`)}
        <div class="row"><span class="lbl">Program number</span><span>${esc(p.number)}</span></div>
        <div class="row"><span class="lbl">Program id</span><code>${esc(id)}</code></div>
      </div></div>
      <div class="sec"><h3>Placement</h3><div class="rows">
        ${row('carrier', 'Carrier', `<select id="pf-carrier" data-f="carrier">${carriers.map((k) => opt(k.id, value(c, p, 'carrier'), String(k.id))).join('')}</select>`)}
      </div></div>
      <div class="sec"><h3>Video</h3><div class="rows">
        ${row('format', 'Format', `<select id="pf-format" data-f="format">${opt('', v('format'), `Default (${inh('format')})`)}${FORMATS.map((f) => opt(f, v('format'))).join('')}</select>`)}
        ${row('max_kbps', 'Max rate', `<input id="pf-max_kbps" data-f="max_kbps" type="number" step="0.5" min="0" placeholder="${esc(inh('max_kbps'))}" value="${esc(v('max_kbps'))}">`, 'Mb/s')}
      </div></div>
      <div class="sec"><h3>Sources</h3><div class="rows">
        ${row('live_input', 'Live input', `<select id="pf-live_input" data-f="live_input">${inputOpts(v('live_input'), 'None')}</select>`)}
        ${row('standby_input', 'Standby input', `<select id="pf-standby_input" data-f="standby_input">${inputOpts(v('standby_input'), `Default (${inh('standby_input')})`)}</select>`)}
      </div></div>
    </div>
    <aside class="help" aria-label="Help">
      <h4>Defaults</h4><p>An empty field takes the plant's default, shown in gray.</p>
      <h4>Short name</h4><p>Up to 7 characters. Receivers show it in the guide.</p>
      <h4>Max rate</h4><p>The most the statmux grants this program. Under load the encoder may lower the format first.</p>
      <h4>Carrier</h4><p>A move takes the program off one carrier and onto another. Check says what viewers see.</p>
      <h4>Check</h4><p>Plans the pending changes and says what Apply would do. Nothing goes to air.</p>
    </aside>
  </div>`;
  if (focus) document.getElementById(focus)?.focus();
}

function updateNow() {
  const host = $('lineup-table');
  host.querySelectorAll('tr[data-id]').forEach((tr) => {
    const lp = liveProgram(tr.dataset.id);
    const el = tr.querySelector('.src');
    if (lp && el && el.textContent !== nowWord(lp)) { el.className = `src ${lp.source === 'slate' ? 'is-bad' : 'is-warn'}`; el.textContent = nowWord(lp); }
    const f = tr.querySelector('[data-force]');
    if (lp && f && document.activeElement !== f && f.value !== lp.forced) f.value = lp.forced;
  });
}

/** A program's source on the air, said only when it is not its live input. */
const nowWord = (lp) => (!lp || lp.source === 'live' ? '' : lp.source);

const FIELD_NAME = {
  virtual_channel: 'Channel', short_name: 'Name', carrier: 'Carrier', format: 'Format',
  max_kbps: 'Max rate', live_input: 'Live input', standby_input: 'Standby input',
  min_kbps: 'Floor rate', long_name: 'Long name', source_id: 'Source id', number: 'Program number',
};
const FIELD_KEY = {
  virtual_channel: 'virtual_channel', short_name: 'short_name', carrier: '(moved)', format: 'video.format',
  max_kbps: 'video.max_kbps', live_input: 'live_input', standby_input: 'standby_input',
};

/** A pending change's value as the operator reads it. */
function showValue(x, v) {
  if (v === '') return x.field === 'live_input' ? 'None' : `Default (${shown(x.field, inherited(x.id, x.field))})`;
  if (x.field === 'max_kbps') return `${(Number(v) / 1000).toFixed(1)} Mb/s`;
  return v;
}

export function drawPending() {
  const pend = pending();
  const { notes } = patch();
  const host = $('pending');
  if (!pend.length) {
    host.innerHTML = '<p class="quiet">No changes.</p>';
  } else {
    host.innerHTML = `<div class="scroll"><table class="t pend"><thead><tr><th scope="col">Program</th><th scope="col">Field</th><th scope="col">From</th><th scope="col">To</th></tr></thead><tbody>${pend.map((x) => {
      const key = x.field === 'mode' ? 'modulator_plan.mode' : `carrier.${x.carrier}.program.${x.id}.${FIELD_KEY[x.field]}`;
      const who = x.field === 'mode' ? 'Modulator' : programLabel(x.id);
      const what = x.field === 'mode' ? 'Mode' : FIELD_NAME[x.field];
      return `<tr title="${esc(key)}"><td>${esc(who)}</td><td>${esc(what)}</td><td>${esc(showValue(x, x.from))}</td><td>${esc(showValue(x, x.to))}</td></tr>`;
    }).join('')}</tbody></table></div>${notes.map((n) => `<p class="note">${esc(n)}</p>`).join('')}`;
  }
  drawActions();
}

function drawActions() {
  const n = pending().length;
  const can = n > 0 && S.checked === signature() && !S.busy;
  $('btn-apply').disabled = !can;
  $('btn-apply').classList.toggle('is-on', can);
  $('btn-check').disabled = n === 0 || S.busy;
  $('btn-discard').disabled = n === 0 || S.busy;
}

/** "20.2 NEWS", as the operator knows a program. */
function programLabel(id) {
  const lp = liveProgram(id);
  return lp ? `${lp.virtual_channel} ${lp.short_name}` : id;
}

/** A reload's change in the operator's terms: the program and the field. */
function changeLabel(c) {
  const last = c.key.split('.').pop().replace(/\[\]$/, '');
  const field = FIELD_NAME[last] ?? last.replace(/_/g, ' ');
  if (c.program) return `${programLabel(c.program)}: ${c.key.endsWith('program[]') ? `${c.change} (${c.url.split('/').slice(0, 2).join(' ')})` : field}`;
  return `${field}: ${c.change}`;
}

// ------------------------------------------------------------------ the report

function list(title, items) {
  if (!items || !items.length) return '';
  return `<div class="rep-h">${esc(title)}</div><ul class="rep-list">${items.map((i) => `<li>${i}</li>`).join('')}</ul>`;
}

/** Shows an answer of a write: its reload report as the API gives it, or its error. */
function report(a, what) {
  const host = $('report');
  const r = a.body?.report;
  if (!r) {
    host.innerHTML = `<div class="rep-head"><span class="outcome out-error">refused</span><span class="rep-meta">${esc(what)}</span></div><p class="err">${esc(a.error)}</p>`;
    return;
  }
  const meta = [what, clock(r.at_unix * 1000)];
  if (r.id != null) meta.push(`reload ${r.id}`);
  let html = `<div class="rep-head"><span class="outcome out-${esc(r.result)}">${esc(r.result)}</span><span class="rep-meta">${esc(meta.join(' · '))}</span></div>`;
  if (r.steps && (r.steps.of > 1 || r.result === 'started')) html += `<p class="rep-meta">steps ${r.steps.done} of ${r.steps.of}${r.result === 'started' ? ' · in flight' : ''}</p>`;
  if (r.error && !r.errors.length) html += `<p class="err">${esc(r.error)}</p>`;
  html += list('Errors', r.errors.map((e) => `<span title="${esc(e.url)}">${esc(e.message)}</span>${e.line != null ? `<span class="sub">line ${e.line} of the line-up</span>` : ''}`));
  html += list('Refused', r.refusals.map((x) => `${esc(x.subject)}: ${esc(x.message)}`));
  html += list('On the air', r.changes.map((c) => `<span title="${esc(c.url)} (${esc(c.class)})">${esc(changeLabel(c))}</span><span class="sub">${esc(c.impact)}</span>`));
  html += list(r.result === 'planned' ? 'Would do' : 'Done', r.actions.map(esc));
  html += list('Still to do', r.pending.map(esc));
  html += list('Waits for', r.waiting.map(esc));
  html += list('Notes', r.notes.map(esc));
  if (a.body.error) html += `<p class="err">${esc(`${a.body.error.code}: ${a.body.error.message}`)}</p>`;
  host.innerHTML = html;
}

// ------------------------------------------------------------------ actions

async function check() {
  const { ops } = patch();
  if (!ops.length) return;
  S.busy = true; drawActions();
  const sig = signature();
  const a = await call('PATCH', '/api/lineup?dry_run=1', { body: ops, type: 'application/json-patch+json' });
  S.busy = false;
  report(a, 'Check');
  S.checked = a.ok && a.body?.report?.result === 'planned' ? sig : null;
  drawActions();
}

async function apply() {
  const { ops } = patch();
  if (!ops.length || S.checked !== signature()) return;
  S.busy = true; drawActions();
  const a = await call('PATCH', '/api/lineup', {
    body: ops, type: 'application/json-patch+json', headers: S.etag ? { 'If-Match': quoted(S.etag) } : {},
  });
  report(a, 'Apply');
  if (a.status === 202) {
    const loc = a.headers.get('Location') || (a.body?.report?.id != null ? `/api/reloads/${a.body.report.id}` : null);
    if (loc) await follow(loc, a);
  }
  S.busy = false;
  if (a.ok) {
    S.drafts.clear();
    S.checked = null;
    await load();
  } else {
    S.checked = null;
    drawActions();
  }
}

/** Follows a reload in steps until it is no longer in flight. */
async function follow(loc, first) {
  for (let i = 0; i < 600; i++) {
    await new Promise((r) => setTimeout(r, 500));
    const a = await call('GET', loc);
    if (!a.ok) { report(a, 'Apply, following'); return; }
    report({ status: a.status, body: { report: a.body.report, written: first.body?.written }, error: '' }, 'Apply, in steps');
    if (!a.body.in_flight) return;
  }
}

async function force(id, to, sel) {
  sel.disabled = true;
  const a = await call('POST', `/api/program/${encodeURIComponent(id)}/source?force=${to}`);
  sel.disabled = false;
  const note = a.ok ? $('lineup-note') : $('lineup-err');
  note.hidden = false;
  note.textContent = a.ok ? `${programLabel(id)}: forced ${a.body.force}. ${a.body.note}` : `Force ${programLabel(id)}: ${a.error}`;
}

export function stageMode(mode) {
  const now = S.lineup?.modulator_plan?.mode ?? '';
  if (mode === now) S.drafts.delete('@mode');
  else S.drafts.set('@mode', mode);
  S.checked = null;
  drawPending();
}
export const stagedMode = () => (S.drafts.has('@mode') ? S.drafts.get('@mode') : null);

export function bind() {
  const page = $('page-lineup');
  page.addEventListener('change', (e) => {
    const t = e.target;
    if (t.dataset.force) { force(t.dataset.force, t.value, t); return; }
    const f = t.dataset.f;
    if (!f) return;
    const id = t.closest('[data-id]')?.dataset.id;
    if (id == null) return;
    S.drafts.set(`${id}|${f}`, typed(f, t.value));
    S.checked = null;
    draw();
  });
  // (the form is a box of fields, not a submission: Enter does not send it anywhere)
  $('lineup-form').addEventListener('submit', (e) => e.preventDefault());
  page.addEventListener('click', (e) => {
    const b = e.target.closest('[data-revert]');
    if (!b) return;
    for (const f of FIELDS) S.drafts.delete(`${b.dataset.revert}|${f}`);
    S.checked = null;
    draw();
  });
  $('btn-check').addEventListener('click', check);
  $('btn-apply').addEventListener('click', apply);
  $('btn-discard').addEventListener('click', () => { S.drafts.clear(); S.checked = null; draw(); });
  $('btn-reread').addEventListener('click', () => { S.checked = null; load(); });
}

export function hasLineup() { return S.lineup != null; }
