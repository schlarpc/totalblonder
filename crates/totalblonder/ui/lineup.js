// The line-up editor (SPEC §13.5, §13.8): the lineup from GET /api/lineup, edits staged as
// pending changes, Check (a dry run of one JSON Patch), Apply (the same patch with If-Match, a
// reload in steps followed through /api/reloads/{id}), Cancel Changes. Three pages edit the
// same pending changes: the programs (#lineup, one program's form #lineup/<id>), the inputs
// (inputs.js: #inputs, #inputs/<id>) and the carriers (carriers.js: #carriers, #carriers/<id>),
// so an input added, a program pointed at it and the old input removed are one reload. The
// source force is on the Watch page (viewer.js).

import { call, seg, quoted } from './api.js';
import { esc, clock } from './fmt.js';
import * as viewer from './viewer.js';
import * as inputsView from './inputs.js';
import * as carriersView from './carriers.js';

export const $ = (id) => document.getElementById(id);

/** The fields a program's row edits. */
const FIELDS = ['virtual_channel', 'short_name', 'carrier', 'format', 'max_kbps', 'live_input', 'standby_input'];
/** The fields kept in a `video` table (a program's or a carrier's). */
export const VIDEO = { format: 'format', max_kbps: 'max_kbps' };
export const FORMATS = ['1080i', '1080p', '720p', '480i'];
/** The input kinds, as the lineup names them (`input.KIND[]`), and each one's keys. */
export const KINDS = ['udp', 'srt', 'rtmp', 'hls', 'file'];
export const KIND_NAME = { udp: 'UDP/RTP', srt: 'SRT', rtmp: 'RTMP', hls: 'HLS', file: 'File' };
export const INPUT_FIELDS = { udp: ['bind', 'sender'], srt: [], rtmp: ['app'], hls: ['url', 'max_variant_kbps'], file: ['path'] };
/** The key that says where a kind's stream comes from (required); RTMP and SRT inputs are on
 * the host's one listener of their kind (`[listen]`), and have none. */
export const MAIN_FIELD = { udp: 'bind', hls: 'url', file: 'path' };
/** What an input takes when it does not set a key (the loader's defaults). */
export const INPUT_DEFAULT = { sender: 'any', app: 'live', decode: 'gpu', clock: 'follow', srt_buffer_ms: '200' };
/** The fields a carrier's row and form edit. */
export const CARRIER_FIELDS = ['destination', 'interface_address', 'tsid', 'format', 'max_kbps', 'standby_input'];
const NUMBER = new Set(['max_kbps', 'max_variant_kbps', 'tsid', 'srt_buffer_ms']);
/** Rates the line-up keeps in kbit/s and the page shows in Mb/s. */
const KBPS = new Set(['max_kbps', 'max_variant_kbps']);

export const S = {
  lineup: null,   // GET /api/lineup's body
  etag: null,     // its ETag (the If-Match of Apply)
  generation: null, // the server's start and the generation it was read at (`started:generation`)
  config: null,   // GET /api/config's body: the host's ports, file directories, interfaces
  // "p:<program>|field", "i:<input>|field", "c:<carrier>|field", "@mode", "@decode", "@clock"
  // → value ('' = not set there)
  drafts: new Map(),
  added: { input: new Map(), carrier: new Set() }, // new inputs (id → kind), new carriers (id)
  removed: { input: new Set(), carrier: new Set() },
  checked: null,  // the patch the last Check planned
  busy: false,
  live: null,
  changedUnder: false,
};
export const pk = (id, f) => `p:${id}|${f}`;
export const ik = (id, f) => `i:${id}|${f}`;
export const ck = (id, f) => `c:${id}|${f}`;

/** The server's run and configuration generation, as one value: either changing means re-read. */
const runOf = (live) => `${live.started_at_unix_ms}:${live.generation}`;

// ------------------------------------------------------------------ the lineup and its drafts

export const programs = () => {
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
export const liveProgram = (id) => S.live?.carriers.flatMap((c) => c.programs).find((p) => p.id === id);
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
export const value = (c, p, f) => (S.drafts.has(pk(p.id, f)) ? S.drafts.get(pk(p.id, f)) : own(c, p, f));

/** Every input: the lineup's, each marked when a pending change removes it, then the new ones. */
export function inputs() {
  const out = [];
  for (const kind of KINDS) {
    for (const e of S.lineup?.input?.[kind] ?? []) out.push({ id: e.id, kind, e, isNew: false, removed: S.removed.input.has(e.id) });
  }
  for (const [id, kind] of S.added.input) out.push({ id, kind, e: null, isNew: true, removed: false });
  return out;
}
export const inOwn = (x, f) => (x.e?.[f] != null ? String(x.e[f]) : '');
export const inValue = (x, f) => (S.drafts.has(ik(x.id, f)) ? S.drafts.get(ik(x.id, f)) : inOwn(x, f));

/** Every carrier, by id (a string): the lineup's, marked when removed, and the new ones. */
export function carriers() {
  const out = (S.lineup?.carrier ?? []).map((c) => ({ id: String(c.id), c, isNew: false, removed: S.removed.carrier.has(String(c.id)) }));
  for (const id of S.added.carrier) out.push({ id, c: null, isNew: true, removed: false });
  return out.sort((a, b) => Number(a.id) - Number(b.id));
}
export const caOwn = (k, f) => {
  const v = VIDEO[f] ? k.c?.video?.[VIDEO[f]] : k.c?.[f];
  return v != null ? String(v) : '';
};
export const caValue = (k, f) => (S.drafts.has(ck(k.id, f)) ? S.drafts.get(ck(k.id, f)) : caOwn(k, f));
/** What a carrier's program gets when neither it nor the carrier sets the field. */
export function carrierDefault(id, f) {
  const d = S.lineup?.defaults;
  if (VIDEO[f]) return d?.video?.[VIDEO[f]] != null ? String(d.video[VIDEO[f]]) : '';
  if (f === 'standby_input') return d?.standby_input ?? '';
  if (f === 'tsid') return String(0x0100 + Number(id));
  return '';
}

/** The programs on a carrier once the pending changes are made. */
export const programsOn = (id) => programs().filter(({ c, p }) => value(c, p, 'carrier') === String(id));

/** Who names an input once the pending changes are made: programs, carriers, the defaults. */
export function usedBy(inputId) {
  const out = [];
  for (const { c, p } of programs()) {
    if (S.removed.carrier.has(String(c.id))) continue;
    for (const [f, word] of [['live_input', 'live'], ['standby_input', 'standby']]) {
      if (value(c, p, f) === inputId) out.push({ href: `#lineup/${encodeURIComponent(p.id)}`, label: `${programLabel(p.id)} (${word})` });
    }
  }
  for (const k of carriers()) {
    if (!k.removed && caValue(k, 'standby_input') === inputId) out.push({ href: `#carriers/${k.id}`, label: `Carrier ${k.id} (standby)` });
  }
  if (S.lineup?.defaults?.standby_input === inputId) out.push({ href: null, label: 'Every program (standby default)' });
  return out;
}

const inputSummary = (x, get) => `${KIND_NAME[x.kind]} ${MAIN_FIELD[x.kind] ? get(x, MAIN_FIELD[x.kind]) : x.kind === 'rtmp' ? get(x, 'app') || 'live' : ''}`.trim();
const carrierSummary = (k, get) => get(k, 'destination');

/** The pending changes: each value whose draft differs from the lineup, and each element added or removed. */
export function pending() {
  const out = [];
  const push = (x) => { if (x.to !== x.from) out.push(x); };
  for (const { c, p } of programs()) {
    for (const f of FIELDS) {
      const k = pk(p.id, f);
      if (S.drafts.has(k)) push({ what: 'program', id: p.id, carrier: c.id, field: f, from: own(c, p, f), to: S.drafts.get(k) });
    }
  }
  for (const x of inputs()) {
    if (x.removed) { out.push({ what: 'input', id: x.id, kind: x.kind, field: '@removed', from: inputSummary(x, inOwn), to: '' }); continue; }
    if (x.isNew) { out.push({ what: 'input', id: x.id, kind: x.kind, field: '@added', from: '', to: inputSummary(x, inValue) }); continue; }
    for (const f of INPUT_FIELDS[x.kind]) {
      const k = ik(x.id, f);
      if (S.drafts.has(k)) push({ what: 'input', id: x.id, kind: x.kind, field: f, from: inOwn(x, f), to: S.drafts.get(k) });
    }
  }
  for (const k of carriers()) {
    if (k.removed) { out.push({ what: 'carrier', id: k.id, field: '@removed', from: carrierSummary(k, caOwn), to: '' }); continue; }
    if (k.isNew) { out.push({ what: 'carrier', id: k.id, field: '@added', from: '', to: carrierSummary(k, caValue) }); continue; }
    for (const f of CARRIER_FIELDS) {
      const key = ck(k.id, f);
      if (S.drafts.has(key)) push({ what: 'carrier', id: k.id, field: f, from: caOwn(k, f), to: S.drafts.get(key) });
    }
  }
  const plant = [
    ['@decode', 'inputs', 'decode', S.lineup?.input?.decode],
    ['@clock', 'inputs', 'clock', S.lineup?.input?.clock],
    ['@srt_buffer_ms', 'inputs', 'srt_buffer_ms', S.lineup?.input?.srt_buffer_ms != null ? String(S.lineup.input.srt_buffer_ms) : undefined],
    ['@mode', 'modulator', 'mode', S.lineup?.modulator_plan?.mode],
  ];
  for (const [key, what, field, from] of plant) {
    if (S.drafts.has(key)) push({ what, id: null, field, from: from ?? '', to: S.drafts.get(key) });
  }
  return out;
}

const typedValue = (f, t) => (NUMBER.has(f) ? Number(t) : t);

/** The pending changes as one JSON Patch over the lineup (RFC 6902; SPEC §13.5.2). */
export function patch() {
  const ops = [];
  const notes = [];
  const pend = pending();
  const L = S.lineup ?? {};
  const set = (path, x) => {
    if (x.to === '') ops.push({ op: 'remove', path });
    else ops.push({ op: x.from === '' ? 'add' : 'replace', path, value: typedValue(x.field, x.to) });
  };
  /** A `video` table's fields: added whole where the element has none. */
  const video = (base, has, xs) => {
    if (!xs.length) return;
    if (!has) {
      const v = {};
      for (const x of xs) if (x.to !== '') v[VIDEO[x.field]] = typedValue(x.field, x.to);
      if (Object.keys(v).length) ops.push({ op: 'add', path: `${base}/video`, value: v });
      return;
    }
    for (const x of xs) set(`${base}/video/${VIDEO[x.field]}`, x);
  };
  const of = (what, field) => pend.filter((x) => x.what === what && (field === undefined || x.field === field));
  const edits = (what) => pend.filter((x) => x.what === what && !x.field.startsWith('@'));

  // The inputs' settings and the new inputs first: a program or a carrier may name one.
  let hasInput = L.input != null;
  const ensureInput = () => { if (!hasInput) { ops.push({ op: 'add', path: '/input', value: {} }); hasInput = true; } };
  for (const x of of('inputs')) { ensureInput(); set(`/input/${x.field}`, x); }
  const lists = new Set(KINDS.filter((k) => L.input?.[k] != null));
  for (const x of of('input', '@added')) {
    ensureInput();
    if (!lists.has(x.kind)) { ops.push({ op: 'add', path: `/input/${x.kind}`, value: [] }); lists.add(x.kind); }
    const v = { id: x.id };
    for (const f of INPUT_FIELDS[x.kind]) {
      const t = S.drafts.get(ik(x.id, f)) ?? '';
      if (t !== '') v[f] = typedValue(f, t);
    }
    ops.push({ op: 'add', path: `/input/${x.kind}/${seg(x.id)}`, value: v });
  }
  // The new carriers: a program may move onto one.
  const newCarriers = of('carrier', '@added');
  if (newCarriers.length && L.carrier == null) ops.push({ op: 'add', path: '/carrier', value: [] });
  for (const x of newCarriers) {
    const v = { id: Number(x.id) };
    for (const f of CARRIER_FIELDS) {
      const t = S.drafts.get(ck(x.id, f)) ?? '';
      if (t === '') continue;
      if (VIDEO[f]) (v.video ??= {})[VIDEO[f]] = typedValue(f, t);
      else v[f] = typedValue(f, t);
    }
    ops.push({ op: 'add', path: `/carrier/${seg(x.id)}`, value: v });
  }
  for (const x of edits('input')) set(`/input/${x.kind}/${seg(x.id)}/${x.field}`, x);
  const byCarrier = new Map();
  for (const x of edits('carrier')) {
    if (!byCarrier.has(x.id)) byCarrier.set(x.id, []);
    byCarrier.get(x.id).push(x);
  }
  for (const [id, xs] of byCarrier) {
    const base = `/carrier/${seg(id)}`;
    for (const x of xs.filter((x) => !VIDEO[x.field])) set(`${base}/${x.field}`, x);
    const c = L.carrier.find((k) => String(k.id) === id);
    video(base, !!c?.video, xs.filter((x) => VIDEO[x.field]));
  }

  // The programs.
  const byProgram = new Map();
  for (const x of of('program')) {
    if (!byProgram.has(x.id)) byProgram.set(x.id, []);
    byProgram.get(x.id).push(x);
  }
  for (const [id, xs] of byProgram) {
    const { c, p } = programs().find((e) => e.p.id === id);
    const base = `/carrier/${seg(c.id)}/program/${seg(id)}`;
    for (const x of xs.filter((x) => !VIDEO[x.field] && x.field !== 'carrier')) set(`${base}/${x.field}`, x);
    video(base, !!p.video, xs.filter((x) => VIDEO[x.field]));
    const move = xs.find((x) => x.field === 'carrier');
    if (move) {
      const to = `/carrier/${seg(move.to)}/program/${seg(id)}`;
      ops.push({ op: 'move', from: base, path: to });
      const target = (L.carrier ?? []).find((k) => String(k.id) === move.to);
      const taken = new Set((target?.program ?? []).map((q) => q.number));
      if (taken.has(p.number)) {
        let n = 1;
        while (taken.has(n)) n++;
        ops.push({ op: 'replace', path: `${to}/number`, value: n });
        notes.push(`${id} takes program number ${n} on carrier ${move.to} (its ${p.number} is taken there)`);
      }
    }
  }

  // What goes, last: nothing that is removed is named by what stays (the loader checks).
  for (const x of of('carrier', '@removed')) ops.push({ op: 'remove', path: `/carrier/${seg(x.id)}` });
  for (const x of of('input', '@removed')) ops.push({ op: 'remove', path: `/input/${x.kind}/${seg(x.id)}` });
  for (const x of of('modulator')) {
    const has = L.modulator_plan?.mode != null;
    ops.push({ op: has ? 'replace' : 'add', path: '/modulator_plan/mode', value: x.to });
  }
  return { ops, notes };
}
/** What Apply sends: Apply needs a Check that planned exactly this. */
const signature = () => JSON.stringify(patch().ops);

/** Stages a value (from a control's `data-what`, `data-id` and `data-f`). */
function stage(what, id, f, raw) {
  const v = typed(f, raw);
  if (what === 'program') S.drafts.set(pk(id, f), v);
  else if (what === 'input') S.drafts.set(ik(id, f), v);
  else if (what === 'carrier') S.drafts.set(ck(id, f), v);
  else if (what === 'inputs') S.drafts.set(`@${f}`, v);
  S.checked = null;
}

/** Drops an element's drafts (`prefix` is `i:<id>|` or `c:<id>|`). */
function dropDrafts(prefix) {
  for (const k of [...S.drafts.keys()]) if (k.startsWith(prefix)) S.drafts.delete(k);
}

/** Adds an input (the error to show, or null). */
export function addInput(kind, rawId) {
  const id = rawId.trim();
  if (!id) return 'An input needs an id.';
  if (!KINDS.includes(kind)) return 'Pick a kind.';
  if (inputs().some((x) => x.id === id)) return `An input named ${id} exists.`;
  S.added.input.set(id, kind);
  S.checked = null;
  return null;
}
/** Adds a carrier (the error to show, or null). */
export function addCarrier(id, destination) {
  if (!/^([1-9]|1[0-6])$/.test(id)) return 'Pick a free carrier.';
  if (carriers().some((k) => k.id === id)) return `Carrier ${id} exists.`;
  if (!destination.trim()) return 'A carrier needs a destination.';
  S.added.carrier.add(id);
  S.drafts.set(ck(id, 'destination'), destination.trim());
  S.checked = null;
  return null;
}

// ------------------------------------------------------------------ reading the lineup

export async function load() {
  const [a, cfg] = await Promise.all([call('GET', '/api/lineup'), call('GET', '/api/config')]);
  if (cfg.ok) S.config = cfg.body;
  inputsView.forget();
  if (!a.ok) { showErr(`GET /api/lineup: ${a.error}`); return; }
  S.lineup = a.body;
  S.etag = a.headers.get('ETag');
  S.generation = S.live ? runOf(S.live) : null;
  S.changedUnder = false;
  // (an element added elsewhere under the same id is the lineup's now; one removed elsewhere is gone)
  const have = new Set(inputs().filter((x) => !x.isNew).map((x) => x.id));
  for (const id of [...S.added.input.keys()]) if (have.has(id)) S.added.input.delete(id);
  for (const id of [...S.removed.input]) if (!have.has(id)) S.removed.input.delete(id);
  const haveC = new Set((S.lineup.carrier ?? []).map((c) => String(c.id)));
  for (const id of [...S.added.carrier]) if (haveC.has(id)) S.added.carrier.delete(id);
  for (const id of [...S.removed.carrier]) if (!haveC.has(id)) S.removed.carrier.delete(id);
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
  const before = JSON.stringify(S.live?.inputs ?? null);
  S.live = live;
  if (!S.lineup) return;
  // (the selects' options, the inputs' state and the inherited values come from the live document)
  if (JSON.stringify(live.inputs) !== before) draw();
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

export const opt = (v, cur, label = v) => `<option value="${esc(v)}"${String(v) === String(cur) ? ' selected' : ''}>${esc(label)}</option>`;

/** A field's value as it is shown and typed: rates in Mb/s (the line-up keeps kbit/s). */
export const shown = (f, v) => (KBPS.has(f) && v !== '' && v != null ? String(Number(v) / 1000) : v);
/** What a typed value is in the line-up. */
const typed = (f, v) => {
  const t = v.trim();
  if (!KBPS.has(f) || t === '' || !Number.isFinite(Number(t))) return t;
  return String(Math.round(Number(t) * 1000));
};

export function cell(changed, html, cls = '') {
  return `<td class="${[changed ? 'is-changed' : '', cls].filter(Boolean).join(' ')}">${html}</td>`;
}

/** The options of an input select: every input that stays or is new (a removed one while chosen). */
export function inputOptions(cur, none) {
  const list = inputs().filter((x) => !x.removed || x.id === cur);
  return opt('', cur, none) + list.map((x) => opt(x.id, cur, `${x.id} (${KIND_NAME[x.kind]})`)).join('');
}

/** The page shown: `programs`, `inputs` or `carriers`, and the element whose form is shown. */
const view = { page: 'lineup', id: null };

/** Shows a page's table (`id` null) or one element's form; reads the line-up the first time. */
export function open(page, id) {
  view.page = page;
  view.id = id;
  if (!S.lineup) { load(); return; }
  draw();
}

/** Keeps the focused control focused across a redraw of `host` (by its id). */
export function keepFocus(host, f) {
  const focus = document.activeElement && host.contains(document.activeElement) ? document.activeElement.id : null;
  f();
  if (focus) document.getElementById(focus)?.focus();
}

export function draw() {
  const { page, id } = view;
  let form = null;
  if (id != null && S.lineup) {
    if (page === 'lineup') form = programs().find((e) => e.p.id === id) ?? null;
    if (page === 'inputs') form = inputs().find((x) => x.id === id) ?? null;
    if (page === 'carriers') form = carriers().find((k) => k.id === id) ?? null;
  }
  $('lineup-list').hidden = page !== 'lineup' || !!form;
  $('inputs-list').hidden = page !== 'inputs' || !!form;
  $('inputs-all').hidden = page !== 'inputs' || !!form;
  $('carriers-list').hidden = page !== 'carriers' || !!form;
  $('lineup-form').hidden = !form;
  $('lineup-crumb').hidden = !form;
  const title = { lineup: 'Line-up', inputs: 'Inputs', carriers: 'Carriers' }[page];
  if (page === 'lineup') {
    $('h-lineup').textContent = form ? `Program ${programLabel(form.p.id)}` : title;
    if (form) drawForm(form.c, form.p); else drawTable();
  } else if (page === 'inputs') {
    $('h-lineup').textContent = form ? `Input ${form.id}` : title;
    if (form) inputsView.drawForm(form); else inputsView.drawTable();
  } else {
    $('h-lineup').textContent = form ? `Carrier ${form.id}` : title;
    if (form) carriersView.drawForm(form); else carriersView.drawTable();
  }
  drawPending();
}

function drawTable() {
  const host = $('lineup-table');
  if (!S.lineup) { host.innerHTML = '<p class="quiet">Reading the line-up…</p>'; return; }
  const pend = pending();
  const isChanged = (id, f) => pend.some((x) => x.what === 'program' && x.id === id && x.field === f);
  const carrierOpts = (cur) => carriers().filter((k) => !k.removed || k.id === cur).map((k) => opt(k.id, cur, k.id)).join('');
  const rows = programs().map(({ c, p }) => {
    const id = p.id;
    const v = (f) => shown(f, value(c, p, f));
    const dirty = pend.some((x) => x.what === 'program' && x.id === id);
    const fid = (f) => `f-${f}-${id}`.replace(/[^A-Za-z0-9_-]/g, '_');
    const inh = (f) => shown(f, inherited(id, f));
    const lp = liveProgram(id);
    return `<tr data-what="program" data-id="${esc(id)}">
      ${cell(isChanged(id, 'virtual_channel'), `<input id="${fid('vc')}" class="f-vc" aria-label="${esc(id)} virtual channel" value="${esc(v('virtual_channel'))}" data-f="virtual_channel">`)}
      ${cell(isChanged(id, 'short_name'), `<input id="${fid('sn')}" class="f-sn" aria-label="${esc(id)} short name" value="${esc(v('short_name'))}" data-f="short_name" maxlength="7">`)}
      ${cell(isChanged(id, 'carrier'), `<select id="${fid('ca')}" aria-label="${esc(id)} carrier" data-f="carrier">${carrierOpts(value(c, p, 'carrier'))}</select>`)}
      ${cell(isChanged(id, 'format'), `<select id="${fid('fm')}" aria-label="${esc(id)} format" data-f="format">${opt('', v('format'), `Default (${inh('format')})`)}${FORMATS.map((f) => opt(f, v('format'))).join('')}</select>`)}
      ${cell(isChanged(id, 'max_kbps'), `<input id="${fid('mk')}" aria-label="${esc(id)} max rate, Mb/s" type="number" step="0.5" min="0" placeholder="${esc(inh('max_kbps'))}" value="${esc(v('max_kbps'))}" data-f="max_kbps" class="f-num">`)}
      ${cell(isChanged(id, 'live_input'), `<select id="${fid('li')}" aria-label="${esc(id)} live input" data-f="live_input">${inputOptions(v('live_input'), 'None')}</select>`)}
      ${cell(isChanged(id, 'standby_input'), `<select id="${fid('si')}" aria-label="${esc(id)} standby input" data-f="standby_input">${inputOptions(v('standby_input'), `Default (${inh('standby_input')})`)}</select>`)}
      <td class="c-now"><span class="src ${lp?.source === 'slate' ? 'is-bad' : 'is-warn'}">${esc(nowWord(lp))}</span></td>
      <td class="c-act"><a href="#lineup/${encodeURIComponent(id)}">Edit</a> ${watchOf(id)}${dirty ? ` <button type="button" class="btn" data-revert="${esc(id)}" aria-label="Revert ${esc(id)}">Revert</button>` : ''}</td>
    </tr>`;
  }).join('');
  keepFocus(host, () => {
    host.innerHTML = `<table class="t lineup"><thead><tr>
      <th scope="col">Channel</th><th scope="col">Name</th><th scope="col">Carrier</th><th scope="col">Format</th><th scope="col">Max Mb/s</th><th scope="col">Live input</th><th scope="col">Standby</th><th scope="col">On air</th><th scope="col"><span class="vh">Actions</span></th>
      </tr></thead><tbody>${rows || '<tr><td colspan="9">No programs.</td></tr>'}</tbody></table>`;
  });
}

/** A form's row: its label, its control, its unit, and what it was while it is changed. */
export function formRow(x, f, label, control, unit = '') {
  return `<div class="row${x ? ' is-changed' : ''}"><label for="pf-${f}">${label}</label>${control}${unit ? `<span class="unit">${unit}</span>` : ''}${x ? `<span class="was">was ${esc(showValue(x, x.from))}</span>` : ''}</div>`;
}

/** One program's settings, WRT-style: sections with their labels, a help column. */
function drawForm(c, p) {
  const host = $('lineup-form');
  const id = p.id;
  const pend = pending();
  const ch = (f) => pend.find((x) => x.what === 'program' && x.id === id && x.field === f);
  const v = (f) => shown(f, value(c, p, f));
  const inh = (f) => shown(f, inherited(id, f));
  const row = (f, label, control, unit) => formRow(ch(f), f, label, control, unit);
  const cur = value(c, p, 'carrier');
  const carrierOpts = carriers().filter((k) => !k.removed || k.id === cur).map((k) => opt(k.id, cur, k.id)).join('');
  $('lineup-crumb').innerHTML = `<a href="#lineup">Line-up</a> › Carrier ${esc(c.id)} › ${esc(p.virtual_channel ?? id)}`;
  host.dataset.what = 'program';
  host.dataset.id = id;
  keepFocus(host, () => {
    host.innerHTML = `<div class="form">
      <div class="fields">
        <div class="sec"><h3>Identity</h3><div class="rows">
          ${row('virtual_channel', 'Virtual channel', `<input id="pf-virtual_channel" data-f="virtual_channel" value="${esc(v('virtual_channel'))}">`)}
          ${row('short_name', 'Short name', `<input id="pf-short_name" data-f="short_name" maxlength="7" value="${esc(v('short_name'))}">`)}
          <div class="row"><span class="lbl">Program number</span><span>${esc(p.number)}</span></div>
          <div class="row"><span class="lbl">Program id</span><code>${esc(id)}</code></div>
        </div></div>
        <div class="sec"><h3>Placement</h3><div class="rows">
          ${row('carrier', 'Carrier', `<select id="pf-carrier" data-f="carrier">${carrierOpts}</select>`)}
        </div></div>
        <div class="sec"><h3>Video</h3><div class="rows">
          ${row('format', 'Format', `<select id="pf-format" data-f="format">${opt('', v('format'), `Default (${inh('format')})`)}${FORMATS.map((f) => opt(f, v('format'))).join('')}</select>`)}
          ${row('max_kbps', 'Max rate', `<input id="pf-max_kbps" data-f="max_kbps" type="number" step="0.5" min="0" placeholder="${esc(inh('max_kbps'))}" value="${esc(v('max_kbps'))}">`, 'Mb/s')}
        </div></div>
        <div class="sec"><h3>Sources</h3><div class="rows">
          ${row('live_input', 'Live input', `<select id="pf-live_input" data-f="live_input">${inputOptions(v('live_input'), 'None')}</select>`)}
          ${row('standby_input', 'Standby input', `<select id="pf-standby_input" data-f="standby_input">${inputOptions(v('standby_input'), `Default (${inh('standby_input')})`)}</select>`)}
        </div></div>
      </div>
      <aside class="help" aria-label="Help">
        <h4>Defaults</h4><p>An empty field takes the plant's default, shown in gray.</p>
        <h4>Short name</h4><p>Up to 7 characters. Receivers show it in the guide.</p>
        <h4>Max rate</h4><p>The most the statmux grants this program. Under load the encoder may lower the format first.</p>
        <h4>Carrier</h4><p>A move takes the program off one carrier and onto another. Check says what viewers see.</p>
        <h4>Inputs</h4><p>An input that is not listed is added on the <a href="#inputs">Inputs</a> page, in the same changes.</p>
        <h4>Check</h4><p>Plans the pending changes and says what Apply would do. Nothing goes to air.</p>
      </aside>
    </div>`;
  });
}

function updateNow() {
  const host = $('lineup-table');
  host.querySelectorAll('tr[data-id]').forEach((tr) => {
    const lp = liveProgram(tr.dataset.id);
    const el = tr.querySelector('.src');
    if (lp && el && el.textContent !== nowWord(lp)) { el.className = `src ${lp.source === 'slate' ? 'is-bad' : 'is-warn'}`; el.textContent = nowWord(lp); }
  });
  if (view.page === 'inputs') inputsView.updateNow();
}

/** A program's source on the air, said only when it is not its live input. */
const nowWord = (lp) => (!lp || lp.source === 'live' ? '' : lp.source);

const FIELD_NAME = {
  virtual_channel: 'Channel', short_name: 'Name', carrier: 'Carrier', format: 'Format',
  max_kbps: 'Max rate', live_input: 'Live input', standby_input: 'Standby input',
  min_kbps: 'Floor rate', long_name: 'Long name', source_id: 'Source id', number: 'Program number',
  bind: 'Address', sender: 'Sender', app: 'Application', srt_buffer_ms: 'SRT latency', url: 'URL',
  max_variant_kbps: 'Max variant', path: 'Path', destination: 'Destination', interface_address: 'Interface',
  tsid: 'TSID', decode: 'Decode', clock: 'Clock', mode: 'Mode', '@added': 'Added', '@removed': 'Removed',
};
const FIELD_KEY = {
  virtual_channel: 'virtual_channel', short_name: 'short_name', carrier: '(moved)', format: 'video.format',
  max_kbps: 'video.max_kbps', live_input: 'live_input', standby_input: 'standby_input',
};
const UNIT = { srt_buffer_ms: ' ms' };

/** A pending change's value as the operator reads it. */
export function showValue(x, v) {
  if (x.field === '@added' || x.field === '@removed') return v === '' ? '—' : v;
  if (v === '') {
    if (x.what === 'program') return x.field === 'live_input' ? 'None' : `Default (${shown(x.field, inherited(x.id, x.field))})`;
    const d = x.what === 'carrier' ? carrierDefault(x.id, x.field) : INPUT_DEFAULT[x.field] ?? '';
    return d ? `Default (${KBPS.has(x.field) ? `${(Number(d) / 1000).toFixed(1)} Mb/s` : `${d}${UNIT[x.field] ?? ''}`})` : 'Default';
  }
  if (KBPS.has(x.field)) return `${(Number(v) / 1000).toFixed(1)} Mb/s`;
  return `${v}${UNIT[x.field] ?? ''}`;
}

/** A pending change's subject, and its key path (the row's tooltip). */
function subject(x) {
  switch (x.what) {
    case 'program': return [programLabel(x.id), `carrier.${x.carrier}.program.${x.id}.${FIELD_KEY[x.field]}`];
    case 'input': return [`Input ${x.id}`, `input.${x.kind}.${x.id}${x.field.startsWith('@') ? '' : `.${x.field}`}`];
    case 'carrier': return [`Carrier ${x.id}`, `carrier.${x.id}${x.field.startsWith('@') ? '' : `.${VIDEO[x.field] ? 'video.' : ''}${x.field}`}`];
    case 'inputs': return ['Inputs', `input.${x.field}`];
    default: return ['Modulator', 'modulator_plan.mode'];
  }
}

export function drawPending() {
  const pend = pending();
  const { notes } = patch();
  const host = $('pending');
  if (!pend.length) {
    host.innerHTML = '<p class="quiet">No changes.</p>';
  } else {
    host.innerHTML = `<div class="scroll"><table class="t pend"><thead><tr><th scope="col">Item</th><th scope="col">Field</th><th scope="col">From</th><th scope="col">To</th></tr></thead><tbody>${pend.map((x) => {
      const [who, key] = subject(x);
      return `<tr title="${esc(key)}"><td>${esc(who)}</td><td>${esc(FIELD_NAME[x.field] ?? x.field)}</td><td>${esc(showValue(x, x.from))}</td><td>${esc(showValue(x, x.to))}</td></tr>`;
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
export function programLabel(id) {
  const lp = liveProgram(id);
  return lp ? `${lp.virtual_channel} ${lp.short_name}` : id;
}

/** A reload's change in the operator's terms: the program, input or carrier, and the field. */
function changeLabel(c) {
  const last = c.key.split('.').pop().replace(/\[\]$/, '');
  const field = FIELD_NAME[last] ?? last.replace(/_/g, ' ');
  const at = c.path ?? [];
  if (!c.program && at[0] === 'input' && at.length >= 3) return `Input ${at[2]}: ${at.length > 3 ? field : c.change}`;
  if (!c.program && at[0] === 'carrier' && at.length >= 2) return `Carrier ${at[1]}: ${at.length > 2 ? field : c.change}`;
  if (c.program) return `${programLabel(c.program)}: ${c.key.endsWith('program[]') ? `${c.change} (${c.url.split('/').slice(0, 2).join(' ')})` : field}`;
  return `${field}: ${c.change}`;
}

// ------------------------------------------------------------------ the report

function list(title, items) {
  if (!items || !items.length) return '';
  return `<div class="rep-h">${esc(title)}</div><ul class="rep-list">${items.map((i) => `<li>${i}</li>`).join('')}</ul>`;
}

/** Shows an answer of a write: its reload report as the API gives it, or its error. */
export function report(a, what) {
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

/** Forgets every pending change. */
function clearAll() {
  S.drafts.clear();
  S.added.input.clear();
  S.added.carrier.clear();
  S.removed.input.clear();
  S.removed.carrier.clear();
  S.checked = null;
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
    clearAll();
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
    const f = t.dataset.f;
    if (!f) return;
    const host = t.closest('[data-what]');
    if (!host) return;
    stage(host.dataset.what, host.dataset.id, f, t.value);
    draw();
  });
  // (the form is a box of fields, not a submission: Enter does not send it anywhere)
  $('lineup-form').addEventListener('submit', (e) => e.preventDefault());
  page.addEventListener('click', (e) => {
    const b = e.target.closest('[data-revert], [data-remove], [data-restore]');
    if (!b) return;
    const what = b.closest('[data-what]')?.dataset.what ?? 'program';
    if (b.dataset.revert != null) {
      const id = b.dataset.revert;
      if (what === 'program') for (const f of FIELDS) S.drafts.delete(pk(id, f));
      else dropDrafts(what === 'input' ? `i:${id}|` : `c:${id}|`);
    } else if (b.dataset.remove != null) {
      const id = b.dataset.remove;
      const added = what === 'input' ? S.added.input : S.added.carrier;
      if (added.has(id)) {
        added.delete(id);
        dropDrafts(what === 'input' ? `i:${id}|` : `c:${id}|`);
      } else {
        (what === 'input' ? S.removed.input : S.removed.carrier).add(id);
      }
    } else {
      (what === 'input' ? S.removed.input : S.removed.carrier).delete(b.dataset.restore);
    }
    S.checked = null;
    draw();
  });
  inputsView.bind();
  carriersView.bind();
  $('btn-check').addEventListener('click', check);
  $('btn-apply').addEventListener('click', apply);
  $('btn-discard').addEventListener('click', () => { clearAll(); draw(); });
  $('btn-reread').addEventListener('click', () => { S.checked = null; load(); });
}

export function hasLineup() { return S.lineup != null; }
