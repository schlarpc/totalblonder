// The line-up editor (SPEC §13.5): the programs from GET /api/lineup, edits staged as pending
// changes, Check (a dry run of one JSON Patch), Apply (the same patch with If-Match, a reload
// in steps followed through /api/reloads/{id}), Discard. Force (POST /api/program/{id}/source)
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
  return p ? viewer.button(c.id, p.number, `${p.virtual_channel} ${p.short_name}`) : '';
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
      showErr('The line-up changed since it was read here (a change elsewhere, or the server restarted). Apply will be refused. Re-read line-up keeps your changes; then check again.');
      drawActions();
    }
  }
  updateNow();
}

// ------------------------------------------------------------------ drawing

const opt = (v, cur, label = v) => `<option value="${esc(v)}"${String(v) === String(cur) ? ' selected' : ''}>${esc(label)}</option>`;

function cell(changed, html) {
  return `<td class="${changed ? 'is-changed' : ''}">${html}</td>`;
}

export function draw() {
  const host = $('lineup-table');
  if (!S.lineup) { host.innerHTML = '<p class="empty">Reading the line-up…</p>'; return; }
  const focus = document.activeElement && host.contains(document.activeElement) ? document.activeElement.id : null;
  const pend = pending();
  const isChanged = (id, f) => pend.some((x) => x.id === id && x.field === f);
  const inputs = S.live?.inputs ?? [];
  const inputOpts = (cur, none) => opt('', cur, none) + inputs.map((i) => opt(i.id, cur, `${i.id} (${i.kind})`)).join('');
  const carriers = S.lineup.carrier ?? [];
  const rows = programs().map(({ c, p }) => {
    const id = p.id;
    const v = (f) => value(c, p, f);
    const dirty = pend.some((x) => x.id === id);
    const fid = (f) => `f-${f}-${id}`.replace(/[^A-Za-z0-9_-]/g, '_');
    const inh = (f) => inherited(id, f);
    const lp = liveProgram(id);
    return `<tr data-id="${esc(id)}" class="${dirty ? 'row-dirty' : ''}">
      ${cell(isChanged(id, 'virtual_channel'), `<input id="${fid('vc')}" class="f-vc" aria-label="${esc(id)} virtual channel" value="${esc(v('virtual_channel'))}" data-f="virtual_channel" size="6">`)}
      ${cell(isChanged(id, 'short_name'), `<input id="${fid('sn')}" class="f-sn" aria-label="${esc(id)} short name" value="${esc(v('short_name'))}" data-f="short_name" size="7">`)}
      <td class="c-id"><code>${esc(id)}</code><span class="sub">number ${p.number} · source ${esc(p.source_id ?? '—')}</span></td>
      ${cell(isChanged(id, 'carrier'), `<select id="${fid('ca')}" aria-label="${esc(id)} carrier" data-f="carrier">${carriers.map((k) => opt(k.id, v('carrier'), `carrier ${k.id}`)).join('')}</select>`)}
      ${cell(isChanged(id, 'format'), `<select id="${fid('fm')}" aria-label="${esc(id)} format" data-f="format">${opt('', v('format'), `inherit (${inh('format')})`)}${FORMATS.map((f) => opt(f, v('format'))).join('')}</select>`)}
      ${cell(isChanged(id, 'max_kbps'), `<input id="${fid('mk')}" aria-label="${esc(id)} max kbit/s" type="number" step="500" min="0" placeholder="${esc(inh('max_kbps'))}" value="${esc(v('max_kbps'))}" data-f="max_kbps" class="f-num">`)}
      ${cell(isChanged(id, 'live_input'), `<select id="${fid('li')}" aria-label="${esc(id)} live input" data-f="live_input">${inputOpts(v('live_input'), '— none —')}</select>`)}
      ${cell(isChanged(id, 'standby_input'), `<select id="${fid('si')}" aria-label="${esc(id)} standby input" data-f="standby_input">${inputOpts(v('standby_input'), `inherit (${inh('standby_input')})`)}</select>`)}
      <td class="c-now"><span class="src src-${lp?.source ?? 'none'}">${esc(nowWord(lp))}</span></td>
      <td><select id="${fid('fo')}" class="f-force" aria-label="${esc(id)} force source (acts now)" data-force="${esc(id)}">${['auto', 'standby', 'slate'].map((f) => opt(f, lp?.forced ?? 'auto')).join('')}</select></td>
      <td class="c-act">${watchOf(id)}${dirty ? `<button type="button" class="btn-revert" data-revert="${esc(id)}" aria-label="Revert ${esc(id)}">Revert</button>` : ''}</td>
    </tr>`;
  }).join('');
  host.innerHTML = `<table class="lineup"><thead><tr>
    <th scope="col">Channel</th><th scope="col">Name</th><th scope="col">Program id</th><th scope="col">Carrier</th><th scope="col">Format</th><th scope="col">Max kbit/s</th><th scope="col">Live input</th><th scope="col">Standby</th><th scope="col">On air</th><th scope="col">Force</th><th scope="col"><span class="vh">Actions</span></th>
    </tr></thead><tbody>${rows || '<tr><td colspan="11">No programs.</td></tr>'}</tbody></table>`;
  if (focus) document.getElementById(focus)?.focus();
  drawPending();
}

function updateNow() {
  const host = $('lineup-table');
  host.querySelectorAll('tr[data-id]').forEach((tr) => {
    const lp = liveProgram(tr.dataset.id);
    const el = tr.querySelector('.src');
    if (lp && el && el.textContent !== nowWord(lp)) { el.className = `src src-${lp.source}`; el.textContent = nowWord(lp); }
    const f = tr.querySelector('[data-force]');
    if (lp && f && document.activeElement !== f && f.value !== lp.forced) f.value = lp.forced;
  });
}

/** A program's source on the air, said only when it is not its live input. */
const nowWord = (lp) => (!lp || lp.source === 'live' ? '' : lp.source);

const FIELD_NAME = {
  virtual_channel: 'channel', short_name: 'name', carrier: 'carrier', format: 'format',
  max_kbps: 'max rate', live_input: 'live input', standby_input: 'standby input',
  min_kbps: 'floor rate', long_name: 'long name', source_id: 'source id', number: 'program number',
};
const FIELD_KEY = {
  virtual_channel: 'virtual_channel', short_name: 'short_name', carrier: '(moved)', format: 'video.format',
  max_kbps: 'video.max_kbps', live_input: 'live_input', standby_input: 'standby_input',
};

function drawPending() {
  const pend = pending();
  const { notes } = patch();
  const host = $('pending');
  if (!pend.length) {
    host.innerHTML = '<p class="empty">No changes.</p>';
  } else {
    host.innerHTML = `<ul class="pending">${pend.map((x) => {
      const key = x.field === 'mode' ? 'modulator_plan.mode' : `carrier.${x.carrier}.program.${x.id}.${FIELD_KEY[x.field]}`;
      const show = (v) => {
        if (v === '') return x.field === 'live_input' ? 'none' : `as inherited (${inherited(x.id, x.field)})`;
        if (x.field === 'max_kbps') return `${(Number(v) / 1000).toFixed(1)} Mbit/s`;
        if (x.field === 'carrier') return `carrier ${v}`;
        return v;
      };
      const who = x.field === 'mode' ? 'Modulator' : programLabel(x.id);
      const what = x.field === 'mode' ? 'mode' : FIELD_NAME[x.field];
      return `<li title="${esc(key)}"><span class="who">${esc(who)}: ${esc(what)}</span><span class="from">${esc(show(x.from))}</span><span aria-hidden="true">→</span><span class="to">${esc(show(x.to))}</span></li>`;
    }).join('')}${notes.map((n) => `<li><span class="derived">${esc(n)}</span></li>`).join('')}</ul>`;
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
  const host = $('lineup-table');
  host.addEventListener('change', (e) => {
    const t = e.target;
    if (t.dataset.force) { force(t.dataset.force, t.value, t); return; }
    const f = t.dataset.f;
    if (!f) return;
    const id = t.closest('tr').dataset.id;
    S.drafts.set(`${id}|${f}`, t.value.trim());
    S.checked = null;
    draw();
  });
  host.addEventListener('click', (e) => {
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
