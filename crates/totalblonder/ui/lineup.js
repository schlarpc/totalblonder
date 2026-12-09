// The line-up editor (SPEC §13.5, §13.8): the lineup from GET /api/lineup, edits staged as
// pending changes, Check (a dry run of one JSON Patch), Apply (the same patch with If-Match, a
// reload in steps followed through /api/reloads/{id}), Cancel Changes. Three pages edit the
// same pending changes: the programs (#lineup, one program's form #lineup/<id>), the inputs
// (inputs.js: #inputs, #inputs/<id>) and the carriers (carriers.js: #carriers, #carriers/<id>),
// so an input added, a program pointed at it and the old input removed are one reload. The
// source force is on the Watch page (viewer.js).

import { call, seg, quoted } from './api.js';
import { esc, clock, stateWord } from './fmt.js';
import * as viewer from './viewer.js';
import * as inputsView from './inputs.js';
import * as carriersView from './carriers.js';
import * as audio from './audio.js';
import * as help from './help.js';
import { q, helpKey } from './help.js';
import * as subtitles from './subtitles.js';
import * as captions from './captions.js';

export const $ = (id) => document.getElementById(id);

/** The fields a program's row and form edit (`number` and `source_id` while it is new). */
const FIELDS = ['virtual_channel', 'short_name', 'long_name', 'carrier', 'format', 'codec', 'max_kbps', 'min_kbps', 'weight', 'live_input', 'standby_input', 'audio', 'raster', 'aspect', 'passthrough', 'captions_from', 'captions_services', 'number', 'source_id'];
/** The plant's defaults the Line-up page edits (`[defaults]`). */
export const DEFAULT_FIELDS = ['format', 'max_kbps', 'standby_input', 'audio'];
export const dk = (f) => `d:|${f}`;
/** The fields kept in a `video` table (a program's or a carrier's). */
export const VIDEO = { format: 'format', codec: 'codec', max_kbps: 'max_kbps', min_kbps: 'min_kbps', weight: 'weight', raster: 'raster', aspect: 'aspect' };
/** The size and shape a program codes (GUIDE §4): the input's, else the format's / one aspect. */
const RASTER_NAME = { input: 'Input', format: 'Format' };
const ASPECT_NAME = { input: 'Input', '4:3': '4:3', '16:9': '16:9' };
/** The video codecs, as the loader names them and as the pages say them. */
export const CODEC_NAME = { mpeg2: 'MPEG-2', h264: 'H.264' };
/** Whether the statmux runs once the pending changes are made (`[statmux] enabled`; on by
 * default): without it the minimum bitrate and weight do nothing. */
export const statmuxOn = () => (S.drafts.has('@statmux') ? S.drafts.get('@statmux') === 'true' : S.lineup?.statmux?.enabled !== false);

/** The fields kept in a `captions` table (inherited key by key, as `video`). */
export const CAPTIONS = { captions_from: 'from', captions_services: 'services' };
/** The captions' sources, as the loader names them, and as the pages say them. */
const CAPTIONS_FROM = [['auto', 'Automatic'], ['input', 'Input captions'], ['input_subtitles', 'Input subtitles'], ['off', 'None']];
export const FORMATS = ['1080i', '1080p', '720p', '480i'];
/** The input kinds, as the lineup names them (`input.KIND[]`), and each one's keys. */
export const KINDS = ['udp', 'srt', 'rtmp', 'hls', 'file'];
export const KIND_NAME = { udp: 'UDP/RTP', srt: 'SRT', rtmp: 'RTMP', hls: 'HLS', file: 'File' };
export const INPUT_FIELDS = { udp: ['bind', 'sender'], srt: [], rtmp: ['app'], hls: ['url', 'max_variant_kbps'], file: ['path', 'subtitles'] };
/** The key that says where a kind's stream comes from (required); RTMP and SRT inputs are on
 * the host's one listener of their kind (`[listen]`), and have none. */
export const MAIN_FIELD = { udp: 'bind', hls: 'url', file: 'path' };
/** What an input takes when it does not set a key (the loader's defaults). */
export const INPUT_DEFAULT = { sender: 'any', app: 'live', decode: 'gpu', clock: 'follow', srt_buffer_ms: '200' };
/** The fields a carrier's row and form edit. */
export const CARRIER_FIELDS = ['destination', 'tsid', 'format', 'max_kbps', 'standby_input'];
const NUMBER = new Set(['max_kbps', 'min_kbps', 'weight', 'max_variant_kbps', 'tsid', 'srt_buffer_ms', 'number', 'source_id']);
/** Fields whose draft is JSON (a whole list). */
const JSON_FIELDS = new Set(['audio', 'subtitles', 'captions_services']);
/** A table's or an element's own value of a field as the page keeps it ('' when not set). */
const said = (f, v) => (v == null ? '' : JSON_FIELDS.has(f) ? JSON.stringify(v) : String(v));
/** Fields the lineup keeps as true or false (GUIDE §12: `passthrough`). */
const BOOL = new Set(['passthrough']);
/** Rates the line-up keeps in kbit/s and the page shows in Mb/s. */
const KBPS = new Set(['max_kbps', 'min_kbps', 'max_variant_kbps']);

export const S = {
  lineup: null,   // GET /api/lineup's body
  etag: null,     // its ETag (the If-Match of Apply)
  generation: null, // the server's start and the generation it was read at (`started:generation`)
  config: null,   // GET /api/config's body: the host's ports and file directories
  // "p:<program>|field", "i:<input>|field", "c:<carrier>|field", "@mode", "@decode", "@clock"
  // → value ('' = not set there)
  drafts: new Map(),
  // new inputs (id → kind), carriers (id), programs (id → its carrier's id)
  added: { input: new Map(), carrier: new Set(), program: new Map() },
  removed: { input: new Set(), carrier: new Set(), program: new Set() },
  checked: null,  // the patch the last review planned (Apply sends exactly this)
  review: null,   // the review shown: {outcome}, or null
  busy: false,
  live: null,
  changedUnder: false,
  started: null,  // the server's start as last seen (a restart clears the report)
};
export const pk = (id, f) => `p:${id}|${f}`;
export const ik = (id, f) => `i:${id}|${f}`;
export const ck = (id, f) => `c:${id}|${f}`;

/** The server's run and configuration generation, as one value: either changing means re-read. */
const runOf = (live) => `${live.started_at_unix_ms}:${live.generation}`;

// ------------------------------------------------------------------ the lineup and its drafts

/** Every program: the lineup's, each marked when a pending change removes it, then the new
 * ones (each under the carrier it was added to; its fields are drafts). */
export const programs = () => {
  const out = [];
  for (const c of S.lineup?.carrier ?? []) {
    for (const p of c.program ?? []) out.push({ c, p, isNew: false, removed: S.removed.program.has(p.id) });
  }
  for (const [id, cid] of S.added.program) {
    const c = (S.lineup?.carrier ?? []).find((k) => String(k.id) === cid) ?? { id: Number(cid) };
    out.push({ c, p: { id, number: Number(S.drafts.get(pk(id, 'number')) ?? 0) }, isNew: true, removed: false });
  }
  return out.sort((a, b) => a.c.id - b.c.id || a.p.number - b.p.number);
};

/** A program's own value of a field ('' when it does not set it). */
function own(c, p, f) {
  if (f === 'carrier') return String(c.id);
  if (VIDEO[f]) return p.video?.[VIDEO[f]] != null ? String(p.video[VIDEO[f]]) : '';
  if (CAPTIONS[f]) return said(f, p.captions?.[CAPTIONS[f]]);
  if (JSON_FIELDS.has(f)) return p[f] != null ? JSON.stringify(p[f]) : '';
  return p[f] != null ? String(p[f]) : '';
}
/** The plant's own default of a field ('' when `[defaults]` does not set it). */
export function defOwn(f) {
  const d = S.lineup?.defaults;
  if (VIDEO[f]) return d?.video?.[VIDEO[f]] != null ? String(d.video[VIDEO[f]]) : '';
  if (CAPTIONS[f]) return said(f, d?.captions?.[CAPTIONS[f]]);
  if (JSON_FIELDS.has(f)) return d?.[f] != null ? JSON.stringify(d[f]) : '';
  return d?.[f] != null ? String(d[f]) : '';
}
export const defValue = (f) => (S.drafts.has(dk(f)) ? S.drafts.get(dk(f)) : defOwn(f));

/** A program's audio tracks once the pending changes are made, and where they come from:
 * its own, its carrier's, the plant's defaults, or, none set anywhere, the input (one track,
 * the input's main audio in its layout: the loader's default). An empty list set at a level
 * is a program without sound. */
export function audioOf(c, p) {
  const mine = value(c, p, 'audio');
  if (mine !== '') return { list: JSON.parse(mine), from: 'program' };
  return audioInherited(c, p);
}
/** What a program's audio would be without tracks of its own: its carrier's, the defaults',
 * or the input's (the way back from tracks set on the program). */
export function audioInherited(c, p) {
  const k = carriers().find((x) => x.id === value(c, p, 'carrier'));
  if (k?.c?.audio) return { list: k.c.audio, from: `carrier ${k.id}` };
  const d = defValue('audio');
  if (d !== '') return { list: JSON.parse(d), from: 'defaults' };
  return { list: [{ layout: 'auto' }], from: 'the input' };
}
export const liveProgram = (id) => S.live?.carriers.flatMap((c) => c.programs).find((p) => p.id === id);
/** A program's Watch control, by where it is on the air now (not where a change puts it). */
const watchOf = (id) => {
  const c = S.live?.carriers.find((k) => k.programs.some((p) => p.id === id));
  const p = c?.programs.find((x) => x.id === id);
  return p ? viewer.button(p.id, `${p.virtual_channel} ${p.short_name}`) : '';
};
/** The program number program `p` has once moved to carrier `to`: its own, unless the
 * running lineup's carrier there has it, then the first one free. */
function movedNumber(p, to) {
  const target = (S.lineup?.carrier ?? []).find((k) => String(k.id) === String(to));
  const taken = new Set((target?.program ?? []).map((q) => q.number));
  let n = p.number;
  if (taken.has(n)) {
    n = 1;
    while (taken.has(n)) n++;
  }
  return n;
}

/** The program number a program's page shows: with a move pending, the one it takes there,
 * and the one it had while they differ. */
function numberShown(e) {
  const to = value(e.c, e.p, 'carrier');
  if (e.isNew || to === String(e.c.id)) return [e.p.number, null];
  const n = movedNumber(e.p, to);
  return [n, n === e.p.number ? null : e.p.number];
}

/** The loader's own default where no level sets a video key (`config::load`): 480i, and a
 * ceiling by the format's height (kbit/s). */
export function loaderDefault(f, format) {
  if (f === 'format') return '480i';
  if (f === 'codec') return 'mpeg2';
  if (f === 'weight') return '1';
  if (f === 'raster' || f === 'aspect') return 'input';
  if (f === 'passthrough') return 'false';
  if (f === 'captions_from') return 'auto';
  if (f === 'min_kbps') return '';
  if (f === 'max_kbps') return String(format.startsWith('1080') ? 15000 : format.startsWith('720') ? 10000 : 4000);
  return '';
}

/** What a program gets when it does not set the field (from the plan that runs). */
function inherited(id, f) {
  // (its carrier's value, else the plant's default, as the pending changes have them; else,
  // the loader's default, what the server runs, for a program it runs)
  const e = programs().find((x) => x.p.id === id);
  const k = e && carriers().find((x) => x.id === value(e.c, e.p, 'carrier'));
  const set = (k && caValue(k, f)) || defValue(f);
  if (set) return set;
  const lp = liveProgram(id);
  // (a pending move: what the new carrier gives, not what the program runs with now)
  const moving = e && !e.isNew && value(e.c, e.p, 'carrier') !== String(e.c.id);
  if (!lp || moving || e?.p[f] != null || (VIDEO[f] && e?.p.video?.[VIDEO[f]] != null)) {
    if (f === 'standby_input') return 'none';
    if (f === 'format') return loaderDefault(f, '');
    const fmt = (e && value(e.c, e.p, 'format')) || inherited(id, 'format');
    return loaderDefault(f, fmt);
  }
  if (f === 'format') return lp.formats[0];
  if (f === 'max_kbps') return String(Math.round(lp.max_bps / 1000));
  if (f === 'codec') return lp.codec ?? 'mpeg2';
  if (f === 'min_kbps') return lp.min_bps ? String(Math.round(lp.min_bps / 1000)) : '';
  if (f === 'standby_input') return lp.standby_input ?? 'none';
  return loaderDefault(f, lp.formats?.[0] ?? '480i');
}
/** Where what a program inherits comes from, as its empty option says it: `from carrier N`,
 * `from defaults`, or `default` (none set: the server's own). */
export function inheritedFrom(id, f) {
  const e = programs().find((x) => x.p.id === id);
  const k = e && carriers().find((x) => x.id === value(e.c, e.p, 'carrier'));
  if (k && caValue(k, f)) return `from carrier ${k.id}`;
  if (defValue(f)) return 'from defaults';
  return 'default';
}

/** A select's options where nothing is inherited (a plant-wide setting): each value once,
 * `cur` chosen. */
export const plainOptions = (choices, cur) => choices.map(([v, t]) => opt(v, cur, t)).join('');

/** A select's options where its empty value inherits: the empty one says what it takes and
 * where from (`480i (from carrier 2)`, `Off (default)`), then each value once. Until
 * 2026-12-08 the empty one said the value alone (Off, On, Off), and read as the first option
 * listed twice (owner's walkthrough). */
export const inheritOptions = (cur, taken, from, choices) => opt('', cur, `${taken} (${from})`) + plainOptions(choices, cur);

/** What program `id` runs with now for a field it does not set (the server's plan), before
 * any pending change: the From side of a change. */
function inheritedNow(id, f) {
  const lp = liveProgram(id);
  if (!lp) return inherited(id, f);
  if (f === 'format') return lp.formats[0];
  if (f === 'max_kbps') return String(Math.round(lp.max_bps / 1000));
  if (f === 'codec') return lp.codec ?? 'mpeg2';
  if (f === 'min_kbps') return lp.min_bps ? String(Math.round(lp.min_bps / 1000)) : '';
  if (f === 'standby_input') return lp.standby_input ?? 'none';
  return inherited(id, f);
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
export const inOwn = (x, f) => (x.e?.[f] == null ? '' : JSON_FIELDS.has(f) ? JSON.stringify(x.e[f]) : String(x.e[f]));
export const inValue = (x, f) => (S.drafts.has(ik(x.id, f)) ? S.drafts.get(ik(x.id, f)) : inOwn(x, f));

/** Every carrier, by id (a string): the lineup's, marked when removed, and the new ones. */
export function carriers() {
  const out = (S.lineup?.carrier ?? []).map((c) => ({ id: String(c.id), c, isNew: false, removed: S.removed.carrier.has(String(c.id)) }));
  for (const id of S.added.carrier) out.push({ id, c: null, isNew: true, removed: false });
  return out.sort((a, b) => Number(a.id) - Number(b.id));
}
export const caOwn = (k, f) => {
  const v = VIDEO[f] ? k.c?.video?.[VIDEO[f]] : CAPTIONS[f] ? k.c?.captions?.[CAPTIONS[f]] : k.c?.[f];
  return said(f, v);
};
export const caValue = (k, f) => (S.drafts.has(ck(k.id, f)) ? S.drafts.get(ck(k.id, f)) : caOwn(k, f));
/** What a carrier's program gets when neither it nor the carrier sets the field. */
export function carrierDefault(id, f) {
  const d = S.lineup?.defaults;
  if (VIDEO[f]) {
    if (d?.video?.[VIDEO[f]] != null) return String(d.video[VIDEO[f]]);
    const k = carriers().find((x) => x.id === String(id));
    return loaderDefault(f, (k && caValue(k, 'format')) || d?.video?.format || '480i');
  }
  if (f === 'standby_input') return d?.standby_input ?? '';
  if (f === 'tsid') return String(0x0100 + Number(id));
  return '';
}

/** The programs on a carrier once the pending changes are made. */
export const programsOn = (id) => programs().filter((e) => !e.removed && value(e.c, e.p, 'carrier') === String(id));

/** Who names an input once the pending changes are made: programs, carriers, the defaults. */
export function usedBy(inputId) {
  const out = [];
  for (const { c, p, removed } of programs()) {
    if (removed || S.removed.carrier.has(String(c.id))) continue;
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
  for (const { c, p, isNew, removed } of programs()) {
    const sum = (get) => `${get(c, p, 'virtual_channel')} ${get(c, p, 'short_name')}, carrier ${get(c, p, 'carrier')}`;
    if (removed) { out.push({ what: 'program', id: p.id, carrier: c.id, field: '@removed', from: sum(own), to: '' }); continue; }
    if (isNew) { out.push({ what: 'program', id: p.id, carrier: c.id, field: '@added', from: '', to: sum(value) }); continue; }
    for (const f of FIELDS) {
      const k = pk(p.id, f);
      if (S.drafts.has(k)) push({ what: 'program', id: p.id, carrier: c.id, field: f, from: own(c, p, f), to: S.drafts.get(k) });
    }
  }
  for (const f of DEFAULT_FIELDS) {
    if (S.drafts.has(dk(f))) push({ what: 'defaults', id: null, field: f, from: defOwn(f), to: S.drafts.get(dk(f)) });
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
    ['@statmux', 'statmux', 'statmux', String(S.lineup?.statmux?.enabled !== false)],
  ];
  if (S.drafts.has('@plan')) {
    push({ what: 'modulator', id: null, field: 'plan', from: planSummary(S.lineup?.modulator_plan), to: planSummary(JSON.parse(S.drafts.get('@plan'))) });
  }
  for (const [key, what, field, from] of plant) {
    if (S.drafts.has(key)) push({ what, id: null, field, from: from ?? '', to: S.drafts.get(key) });
  }
  return out;
}

const typedValue = (f, t) => (NUMBER.has(f) ? Number(t) : BOOL.has(f) ? t === 'true' : JSON_FIELDS.has(f) ? JSON.parse(t) : t);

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
  /** Another inherited table's fields (`captions`), as `video`. */
  const table = (base, name, map, has, xs) => {
    if (!xs.length) return;
    if (!has) {
      const v = {};
      for (const x of xs) if (x.to !== '') v[map[x.field]] = typedValue(x.field, x.to);
      if (Object.keys(v).length) ops.push({ op: 'add', path: `${base}/${name}`, value: v });
      return;
    }
    for (const x of xs) set(`${base}/${name}/${map[x.field]}`, x);
  };
  const of = (what, field) => pend.filter((x) => x.what === what && (field === undefined || x.field === field));
  const edits = (what) => pend.filter((x) => x.what === what && !x.field.startsWith('@'));

  // The inputs' settings and the new inputs first: a program or a carrier may name one.
  let hasInput = L.input != null;
  const ensureInput = () => { if (!hasInput) { ops.push({ op: 'add', path: '/input', value: {} }); hasInput = true; } };
  for (const x of of('inputs')) { ensureInput(); set(`/input/${x.field}`, x); }
  // the statmux on or off ([statmux] enabled)
  for (const x of of('statmux')) {
    const on = x.to === 'true';
    if (L.statmux == null) ops.push({ op: 'add', path: '/statmux', value: { enabled: on } });
    else ops.push({ op: L.statmux.enabled == null ? 'add' : 'replace', path: '/statmux/enabled', value: on });
  }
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
  // The plant's defaults.
  const defs = of('defaults');
  if (defs.length) {
    if (L.defaults == null) ops.push({ op: 'add', path: '/defaults', value: {} });
    for (const x of defs.filter((x) => !VIDEO[x.field])) set(`/defaults/${x.field}`, x);
    video('/defaults', !!L.defaults?.video, defs.filter((x) => VIDEO[x.field]));
  }
  // The new programs, each under its carrier, with what it was given.
  for (const x of of('program', '@added')) {
    const e = programs().find((y) => y.p.id === x.id);
    const v = { id: x.id };
    for (const f of FIELDS) {
      if (f === 'carrier') continue;
      const t = S.drafts.get(pk(x.id, f)) ?? '';
      if (t === '') continue;
      if (VIDEO[f]) (v.video ??= {})[VIDEO[f]] = typedValue(f, t);
      else if (CAPTIONS[f]) (v.captions ??= {})[CAPTIONS[f]] = typedValue(f, t);
      else v[f] = typedValue(f, t);
    }
    ops.push({ op: 'add', path: `/carrier/${seg(value(e.c, e.p, 'carrier'))}/program/${seg(x.id)}`, value: v });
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
  for (const x of edits('program')) {
    if (!byProgram.has(x.id)) byProgram.set(x.id, []);
    byProgram.get(x.id).push(x);
  }
  for (const [id, xs] of byProgram) {
    const { c, p } = programs().find((e) => e.p.id === id);
    const base = `/carrier/${seg(c.id)}/program/${seg(id)}`;
    for (const x of xs.filter((x) => !VIDEO[x.field] && !CAPTIONS[x.field] && x.field !== 'carrier')) set(`${base}/${x.field}`, x);
    video(base, !!p.video, xs.filter((x) => VIDEO[x.field]));
    table(base, 'captions', CAPTIONS, !!p.captions, xs.filter((x) => CAPTIONS[x.field]));
    const move = xs.find((x) => x.field === 'carrier');
    if (move) {
      const to = `/carrier/${seg(move.to)}/program/${seg(id)}`;
      ops.push({ op: 'move', from: base, path: to });
      const n = movedNumber(p, move.to);
      if (n !== p.number) {
        ops.push({ op: 'replace', path: `${to}/number`, value: n });
        notes.push(`${programLabel(id)}: program number ${p.number} → ${n} on carrier ${move.to}`);
      }
      // (what it inherits from its carrier and does not set itself: the move changes it)
      for (const f of ['standby_input', 'format', 'max_kbps']) {
        if (value(c, p, f) !== '') continue;
        const from = carriers().find((k) => k.id === String(c.id));
        const wasOf = (g) => (from && caValue(from, g)) || defValue(g);
        // (none set at any level: the loader's own default, as `inherited` gives it)
        const was = wasOf(f) || (f === 'standby_input' ? 'none' : loaderDefault(f, value(c, p, 'format') || wasOf('format') || '480i'));
        const now = inherited(id, f) || (f === 'standby_input' ? 'none' : '');
        if (was !== now) {
          notes.push(`${programLabel(id)}: ${FIELD_NAME[f].toLowerCase()} ${showValue({ what: 'carrier', id: String(c.id), field: f }, was)} → ${showValue({ what: 'carrier', id: move.to, field: f }, now)} on carrier ${move.to}`);
        }
      }
    }
  }

  // What goes, last: nothing that is removed is named by what stays (the loader checks).
  for (const x of of('program', '@removed')) ops.push({ op: 'remove', path: `/carrier/${seg(x.carrier)}/program/${seg(x.id)}` });
  for (const x of of('carrier', '@removed')) ops.push({ op: 'remove', path: `/carrier/${seg(x.id)}` });
  // (the last input of a kind: its whole list, so the file keeps no empty one)
  for (const kind of KINDS) {
    const gone = of('input', '@removed').filter((x) => x.kind === kind);
    if (!gone.length) continue;
    const stays = inputs().some((x) => x.kind === kind && !x.removed);
    if (stays) for (const x of gone) ops.push({ op: 'remove', path: `/input/${kind}/${seg(x.id)}` });
    else ops.push({ op: 'remove', path: `/input/${kind}` });
  }
  // the modulator's plan: made whole where the lineup has none (a new install), else its
  // level and each module's first channel
  let planMade = false;
  if (S.drafts.has('@plan')) {
    const P = JSON.parse(S.drafts.get('@plan'));
    if (L.modulator_plan?.level_dbmv == null) {
      const value = { mode: S.drafts.get('@mode') ?? P.mode ?? 'apply', level_dbmv: P.level_dbmv, rf_module: P.rf.map((c, i) => ({ first_rf_channel: c, ...modKeys(P.mods?.[i]) })) };
      ops.push({ op: 'add', path: '/modulator_plan', value });
      planMade = true;
    } else {
      if (P.level_dbmv !== L.modulator_plan.level_dbmv) ops.push({ op: 'replace', path: '/modulator_plan/level_dbmv', value: P.level_dbmv });
      // (a module by its place, from 1, as every list without ids is named; SPEC §13.5.2)
      P.rf.forEach((c, i) => {
        const was = L.modulator_plan.rf_module?.[i];
        const at = `/modulator_plan/rf_module/${i + 1}`;
        if (was == null) {
          ops.push({ op: 'add', path: '/modulator_plan/rf_module/-', value: { first_rf_channel: c, ...modKeys(P.mods?.[i]) } });
          return;
        }
        if (was.first_rf_channel !== c) ops.push({ op: 'replace', path: `${at}/first_rf_channel`, value: c });
        for (const k of ['modulation', 'channel_plan']) {
          const want = modKeys(P.mods?.[i])[k];
          if (want != null && want !== was[k]) ops.push({ op: was[k] != null ? 'replace' : 'add', path: `${at}/${k}`, value: want });
          else if (want == null && was[k] != null) ops.push({ op: 'remove', path: `${at}/${k}` });
        }
      });
    }
  }
  for (const x of of('modulator')) {
    if (x.field !== 'mode' || planMade) continue;
    const has = L.modulator_plan?.mode != null;
    ops.push({ op: has ? 'replace' : 'add', path: '/modulator_plan/mode', value: x.to });
  }
  return { ops, notes };
}
/** What Apply sends: Apply needs a Check that planned exactly this. */
const signature = () => JSON.stringify(patch().ops);

/** Stages a value (from a control's `data-what`, `data-id` and `data-f`). */
export function stage(what, id, f, raw) {
  const v = typed(f, raw);
  if (what === 'program') S.drafts.set(pk(id, f), v);
  else if (what === 'input') S.drafts.set(ik(id, f), v);
  else if (what === 'carrier') S.drafts.set(ck(id, f), v);
  else if (what === 'inputs') {
    // (a setting of every input lists each value once, the one in force chosen: choosing
    // the one in force again takes the draft back)
    const now = S.lineup?.input?.[f] != null ? String(S.lineup.input[f]) : '';
    if (v === now || (now === '' && v === INPUT_DEFAULT[f] && f !== 'srt_buffer_ms')) S.drafts.delete(`@${f}`);
    else S.drafts.set(`@${f}`, v);
  }
  else if (what === 'defaults') S.drafts.set(dk(f), v);
  else if (what === 'statmux') {
    // (the lineup's own value again takes the draft back)
    if (v === String(S.lineup?.statmux?.enabled === true)) S.drafts.delete('@statmux');
    else S.drafts.set('@statmux', v);
  }
  S.checked = null;
}

/** A program's caption services once the pending changes are made, and where they come
 * from: its own, its carrier's, the plant's defaults, or none set anywhere, one in English
 * (the loader's default). */
export function captionServicesOf(c, p, own = true) {
  const mine = own ? value(c, p, 'captions_services') : '';
  if (mine !== '') return { list: JSON.parse(mine), from: 'program' };
  const k = carriers().find((x) => x.id === value(c, p, 'carrier'));
  if (k?.c?.captions?.services) return { list: k.c.captions.services, from: `carrier ${k.id}` };
  const d = S.lineup?.defaults?.captions?.services;
  if (d) return { list: d, from: 'defaults' };
  return { list: captions.DEFAULT, from: 'default' };
}

/** The audio list a host of the page (a program's form, the defaults box) has now. */
function audioDraft(host) {
  if (host.dataset.what === 'defaults') {
    const d = defValue('audio');
    return d ? JSON.parse(d) : [];
  }
  const e = programs().find((x) => x.p.id === host.dataset.id);
  const v = e ? value(e.c, e.p, 'audio') : '';
  return v ? JSON.parse(v) : [];
}

/** Drops an element's drafts (`prefix` is `p:<id>|`, `i:<id>|` or `c:<id>|`). */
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
/** Adds a program to carrier `cid` (the error to show, or null): its number the first free
 * there, its channel after the carrier's last, a source id no program has. */
export function addProgram(cid, rawId) {
  const id = rawId.trim();
  if (!id) return 'A program needs an id.';
  if (programs().some((e) => e.p.id === id)) return `A program named ${id} exists.`;
  if (!carriers().some((k) => k.id === cid && !k.removed)) return 'Pick a carrier.';
  const on = programsOn(cid);
  const taken = new Set(on.map((e) => Number(value(e.c, e.p, 'number') || e.p.number)));
  let n = 1;
  while (taken.has(n)) n++;
  if (n > 6) return `Carrier ${cid} is full (6 programs).`;
  const all = programs();
  const vcs = all.map((e) => value(e.c, e.p, 'virtual_channel')).filter(Boolean);
  const minor = (x) => Number(x.split('.')[1]);
  const last = on.map((e) => value(e.c, e.p, 'virtual_channel')).filter(Boolean).sort((a, b) => minor(a) - minor(b)).pop();
  // (after the carrier's last channel; a carrier with none takes a major number of its own,
  // 20 on a plant with none)
  let vc = '';
  const majors = vcs.map((x) => Number(x.split('.')[0])).filter(Number.isFinite);
  const [maj, min] = last && on.length && /^\d+\.\d+$/.test(last)
    ? last.split('.').map(Number)
    : [majors.length ? Math.max(...majors) + 1 : 20, 0];
  let m = min + 1;
  while (vcs.includes(`${maj}.${m}`)) m++;
  vc = `${maj}.${m}`;
  // (never one given before, to any service: the state file's, GET /api/config)
  const given = Object.keys(S.config?.source_ids_given ?? {}).map(Number);
  const sid = Math.max(0, ...given, ...all.map((e) => Number(value(e.c, e.p, 'source_id')) || 0)) + 1;
  S.added.program.set(id, cid);
  S.drafts.set(pk(id, 'number'), String(n));
  S.drafts.set(pk(id, 'source_id'), String(sid));
  S.drafts.set(pk(id, 'short_name'), id.slice(0, 7).toUpperCase());
  if (vc) S.drafts.set(pk(id, 'virtual_channel'), vc);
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
  if (!a.ok) { if (a.status !== 401) showErr(`Line-up not read: ${a.error}`); return; }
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
  const haveP = new Set(programs().filter((e) => !e.isNew).map((e) => e.p.id));
  for (const id of [...S.added.program.keys()]) if (haveP.has(id)) S.added.program.delete(id);
  for (const id of [...S.removed.program]) if (!haveP.has(id)) S.removed.program.delete(id);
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
  if (JSON.stringify(live.inputs) !== before) drawKeepingFocus();
  // (read before the first live document: it is that one's)
  if (S.generation == null) S.generation = runOf(live);
  // (the server restarted: the report on the page is the server before's)
  if (S.started != null && live.started_at_unix_ms !== S.started) {
    closeReview();
  }
  S.started = live.started_at_unix_ms;
  if (runOf(live) !== S.generation) {
    if (pending().length === 0 && !S.busy) { load(); return; }
    if (!S.changedUnder) {
      S.changedUnder = true;
      showErr('The line-up was changed on the server. Press Re-read, then review your changes again. Your changes are kept.');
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

/** A row's Revert: there on every row, so staging an edit never widens the actions column and
 * moves the table (owner, 2026-12-08); shown on a row with edits only. */
export const revertBtn = (id, label, on) => (on
  ? `<button type="button" class="btn" data-revert="${esc(id)}" aria-label="Revert ${esc(label)}">Revert</button>`
  : '<button type="button" class="btn slot" disabled aria-hidden="true" tabindex="-1">Revert</button>');

export function cell(changed, html, cls = '') {
  return `<td class="${[changed ? 'is-changed' : '', cls].filter(Boolean).join(' ')}">${html}</td>`;
}

/** The options of an input select: every input that stays or is new (a removed one while chosen). */
/** A TSID as every page says it: decimal, as it is entered, with its hex (the PAT's). */
export const tsidName = (n) => (n === '' || n == null ? '' : `${n} (0x${Number(n).toString(16).padStart(4, '0')})`);

/** A standby input as the pages name it: none is the slate (one wording on every page). */
export const standbyName = (v) => (!v || v === 'none' ? 'slate' : v);

export function inputOptions(cur, none) {
  const list = inputs().filter((x) => !x.removed || x.id === cur);
  return opt('', cur, none) + list.map((x) => opt(x.id, cur, `${x.id} (${KIND_NAME[x.kind]})`)).join('');
}

/** The page shown: `programs`, `inputs` or `carriers`, and the element whose form is shown. */
const view = { page: 'lineup', id: null };

/** Shows a page's table (`id` null) or one element's form; reads the line-up the first time. */
export function open(page, id, params = new URLSearchParams()) {
  view.page = page;
  view.id = id;
  // (#carriers?add=N: the Carriers page's add row with slot N chosen, from the Modulator's
  // empty slot)
  view.add = page === 'carriers' ? params.get('add') : null;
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
  $('defaults-box').hidden = page !== 'lineup' || !!form;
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
    if (form) carriersView.drawForm(form); else carriersView.drawTable(view.add);
    view.add = null;
  }
  markDefaults($('page-lineup'));
  help.refresh($('page-lineup'));
  drawPending();
}

/** Grays each select left at its first, empty option: the value it takes when not set. */
export function markDefaults(root) {
  for (const s of root.querySelectorAll('select')) {
    s.classList.toggle('dflt', s.value === '' && s.options[0]?.value === '');
  }
}

function drawTable() {
  const host = $('lineup-table');
  if (!S.lineup) { host.innerHTML = '<p class="quiet">Reading the line-up…</p>'; return; }
  const pend = pending();
  const isChanged = (id, f) => pend.some((x) => x.what === 'program' && x.id === id && x.field === f);
  const carrierOpts = (cur) => carriers().filter((k) => !k.removed || k.id === cur).map((k) => opt(k.id, cur, k.id)).join('');
  // (the rows come by carrier: the first of each carrier's after the first carrier is ruled off)
  let prevCarrier = null;
  const rows = programs().map(({ c, p, isNew, removed }) => {
    const id = p.id;
    const v = (f) => shown(f, value(c, p, f));
    const dirty = pend.some((x) => x.what === 'program' && x.id === id && !x.field.startsWith('@'));
    const grp = prevCarrier != null && c.id !== prevCarrier ? ' grp' : '';
    prevCarrier = c.id;
    if (removed) {
      return `<tr data-what="program" data-id="${esc(id)}" class="is-removed${grp}">
        ${['virtual_channel', 'short_name', 'carrier', 'format', 'max_kbps', 'live_input', 'standby_input'].map((f) => cell(true, esc(v(f)))).join('')}
        <td></td><td class="c-act"><button type="button" class="btn" data-restore="${esc(id)}" aria-label="Keep ${esc(id)}">Keep</button></td></tr>`;
    }
    const isChangedHere = (f) => isNew || isChanged(id, f);
    const quiet = !audioOf(c, p).list.length;
    const fid = (f) => `f-${f}-${id}`.replace(/[^A-Za-z0-9_-]/g, '_');
    const inh = (f) => shown(f, inherited(id, f));
    const lp = liveProgram(id);
    return `<tr data-what="program" data-id="${esc(id)}"${grp ? ' class="grp"' : ''}>
      ${cell(isChangedHere('virtual_channel'), `<input id="${fid('vc')}" class="f-vc" aria-label="${esc(id)} virtual channel" value="${esc(v('virtual_channel'))}" data-f="virtual_channel">`)}
      ${cell(isChangedHere('short_name'), `<input id="${fid('sn')}" class="f-sn" aria-label="${esc(id)} short name" value="${esc(v('short_name'))}" data-f="short_name" maxlength="7">`)}
      ${cell(isChangedHere('carrier'), `<select id="${fid('ca')}" aria-label="${esc(id)} carrier" data-f="carrier">${carrierOpts(value(c, p, 'carrier'))}</select>`)}
      ${cell(isChangedHere('format'), `<select id="${fid('fm')}" aria-label="${esc(id)} format" data-f="format">${inheritOptions(v('format'), inh('format'), inheritedFrom(id, 'format'), FORMATS.map((f) => [f, f]))}</select>`)}
      ${cell(isChangedHere('max_kbps'), `<input id="${fid('mk')}" aria-label="${esc(id)} maximum bitrate, Mb/s" type="number" step="0.5" min="1" max="40" placeholder="${esc(inh('max_kbps'))}" value="${esc(v('max_kbps'))}" data-f="max_kbps" class="f-num">`)}
      ${cell(isChangedHere('live_input'), `<select id="${fid('li')}" aria-label="${esc(id)} live input" data-f="live_input">${inputOptions(v('live_input'), 'None')}</select>`)}
      ${cell(isChangedHere('standby_input'), `<select id="${fid('si')}" aria-label="${esc(id)} standby input" data-f="standby_input">${inputOptions(v('standby_input'), `${standbyName(inh('standby_input'))} (${inheritedFrom(id, 'standby_input')})`)}</select>`)}
      <td class="c-now"><span class="src">${isNew ? 'new' : nowHtml(lp)}</span>${quiet ? ` ${stateWord('no sound', 'warn')}` : ''}</td>
      <td class="c-act"><a class="btn" href="#lineup/${encodeURIComponent(id)}">Edit</a> ${isNew ? '' : watchOf(id)} <button type="button" class="btn" data-remove="${esc(id)}" aria-label="Remove ${esc(id)}">Remove</button> ${revertBtn(id, id, dirty && !isNew)}</td>
    </tr>`;
  }).join('');
  keepFocus(host, () => {
    host.innerHTML = `<table class="t lineup"><thead><tr>
      <th scope="col">Channel</th><th scope="col">Name</th><th scope="col">Carrier</th><th scope="col">Format</th><th scope="col" class="n">Max Mb/s</th><th scope="col">Live input</th><th scope="col">Standby</th><th scope="col">On air</th><th scope="col"><span class="vh">Actions</span></th>
      </tr></thead><tbody>${rows || '<tr><td colspan="9">No programs.</td></tr>'}</tbody></table>`;
  });
  drawAddProgram();
  drawDefaults();
}

/** The add row's carriers (those that stay or are new). */
function drawAddProgram() {
  const sel = $('ap-carrier');
  const list = carriers().filter((k) => !k.removed);
  const cur = list.some((k) => k.id === sel.value) ? sel.value : list[0]?.id;
  const html = list.map((k) => opt(k.id, cur, `Carrier ${k.id}`)).join('');
  if (sel.innerHTML !== html) sel.innerHTML = html;
  $('ap-add').disabled = list.length === 0;
  $('ap-none').hidden = list.length > 0;
}

/** What every program takes when neither it nor its carrier sets it (`[defaults]`). */
function drawDefaults() {
  const host = $('defaults-rows');
  const pend = pending();
  const ch = (f) => pend.find((x) => x.what === 'defaults' && x.field === f);
  const v = (f) => shown(f, defValue(f));
  const row = (f, label, control, unit) => formRow(ch(f), f, label, control, unit, 'df', helpKey('defaults', f));
  keepFocus(host, () => {
    host.innerHTML = row('format', 'Format', `<select id="df-format" data-f="format">${inheritOptions(v('format'), '480i', 'default', FORMATS.map((f) => [f, f]))}</select>`)
      + row('max_kbps', 'Maximum bitrate', `<input id="df-max_kbps" data-f="max_kbps" type="number" step="0.5" min="1" max="40" placeholder="${esc(shown('max_kbps', loaderDefault('max_kbps', defValue('format') || '480i')))}" value="${esc(v('max_kbps'))}">`, 'Mb/s')
      + row('standby_input', 'Standby input', `<select id="df-standby_input" data-f="standby_input">${inputOptions(v('standby_input'), 'slate (default)')}</select>`)
      + `<div class="row${ch('audio') ? ' is-changed' : ''}"><span class="lbl">Audio${q('audio')}</span>${audio.editor(defValue('audio'), null)}</div>`
      // (the statmux on or off is applied by a restart alone, so it is said, not edited:
      // a control here could only stage a change every Check refuses; GUIDE §8 says how)
      + `<div class="row"><span class="lbl">Statmux</span><span class="val">${statmuxOn() ? 'On' : 'Off'}</span></div>`;
  });
}

/** A form's row: its label and its help's "?" (`help`, the field's own by default), its
 * control, its unit, and what it was while it is changed. */
export function formRow(x, f, label, control, unit = '', pre = 'pf', help = f) {
  // (the control, its unit and what it was in one cell: a line that wraps stays in the
  // fields' column, not under the label)
  return `<div class="row${x ? ' is-changed' : ''}"><span class="lbl"><label for="${pre}-${f}">${label}</label>${q(help)}</span><span class="fld">${control}${unit ? `<span class="unit">${unit}</span>` : ''}${x ? `<span class="was">was ${esc(showValue(x, x.from, 'from'))}</span>` : ''}</span></div>`;
}

/** The help column's intro on a form whose empty fields inherit. */
export const INHERIT_INTRO = '<p>A field left empty uses the value shown in gray.</p><p>Press <b>?</b> beside a field for its help.</p>';

/** One program's form, as `drawForm` draws it. */
function formHtml(c, p) {
  const id = p.id;
  const pend = pending();
  const ch = (f) => pend.find((x) => x.what === 'program' && x.id === id && x.field === f);
  const v = (f) => shown(f, value(c, p, f));
  const inh = (f) => shown(f, inherited(id, f));
  const from = (f) => inheritedFrom(id, f);
  const row = (f, label, control, unit) => formRow(ch(f), f, label, control, unit);
  const cur = value(c, p, 'carrier');
  const carrierOpts = carriers().filter((k) => !k.removed || k.id === cur).map((k) => opt(k.id, cur, k.id)).join('');
  const e = programs().find((x) => x.p.id === id);
  const isNew = !!e?.isNew;
  // (a new program: its number among those free on its carrier, and its source id, are its own to set)
  const taken = new Set(programsOn(cur).filter((x) => x.p.id !== id).map((x) => Number(value(x.c, x.p, 'number') || x.p.number)));
  const numbers = [1, 2, 3, 4, 5, 6].filter((n) => !taken.has(n) || String(n) === v('number'));
  return `<div class="form">
      <div class="fields">
        <div class="sec"><h3>Identity</h3><div class="rows">
          ${row('virtual_channel', 'Virtual channel', `<input id="pf-virtual_channel" data-f="virtual_channel" value="${esc(v('virtual_channel'))}">`)}
          ${row('short_name', 'Short name', `<input id="pf-short_name" data-f="short_name" maxlength="7" value="${esc(v('short_name'))}">`)}
          ${row('long_name', 'Long name', `<input id="pf-long_name" data-f="long_name" value="${esc(v('long_name'))}">`)}
          ${isNew
            ? row('number', 'Program number', `<select id="pf-number" data-f="number">${numbers.map((n) => opt(n, v('number'))).join('')}</select>`)
              + row('source_id', 'Source ID', `<input id="pf-source_id" data-f="source_id" type="number" min="1" max="4095" value="${esc(v('source_id'))}">`)
            : (([n, was]) => `<div class="row${was != null ? ' is-changed' : ''}"><span class="lbl">Program number${q('number')}</span><span>${esc(n)}</span>${was != null ? `<span class="was">was ${esc(was)}</span>` : ''}</div>`)(numberShown(e))}
          <div class="row"><span class="lbl">Program ID</span><code>${esc(id)}</code>${isNew ? '<span class="was">new</span>' : ''}</div>
        </div></div>
        <div class="sec"><h3>Placement</h3><div class="rows">
          ${row('carrier', 'Carrier', `<select id="pf-carrier" data-f="carrier">${carrierOpts}</select>`)}
        </div></div>
        <div class="sec"><h3>Video</h3><div class="rows">
          ${row('format', 'Format', `<select id="pf-format" data-f="format">${inheritOptions(v('format'), inh('format'), from('format'), FORMATS.map((f) => [f, f]))}</select>`)}
          ${row('codec', 'Codec', `<select id="pf-codec" data-f="codec">${inheritOptions(v('codec'), CODEC_NAME[inh('codec')] ?? inh('codec'), from('codec'), Object.entries(CODEC_NAME))}</select>`)}
          ${row('max_kbps', 'Maximum bitrate', `<input id="pf-max_kbps" data-f="max_kbps" type="number" step="0.5" min="1" max="40" placeholder="${esc(inh('max_kbps'))}" value="${esc(v('max_kbps'))}">`, 'Mb/s')}
          ${row('min_kbps', 'Minimum bitrate', `<input id="pf-min_kbps" data-f="min_kbps" type="number" step="0.5" min="1" max="40" placeholder="${esc(inh('min_kbps') || 'none')}" value="${esc(v('min_kbps'))}">`, 'Mb/s')}
          ${row('raster', 'Raster', `<select id="pf-raster" data-f="raster">${inheritOptions(v('raster'), RASTER_NAME[inh('raster')] ?? inh('raster'), from('raster'), Object.entries(RASTER_NAME))}</select>`)}
          ${row('aspect', 'Aspect', `<select id="pf-aspect" data-f="aspect">${inheritOptions(v('aspect'), ASPECT_NAME[inh('aspect')] ?? inh('aspect'), from('aspect'), Object.entries(ASPECT_NAME))}</select>`)}
          ${row('passthrough', 'Passthrough', `<select id="pf-passthrough" data-f="passthrough">${inheritOptions(v('passthrough'), inh('passthrough') === 'true' ? 'On' : 'Off', from('passthrough'), [['true', 'On'], ['false', 'Off']])}</select>`)}
          ${row('weight', 'Weight', `<input id="pf-weight" data-f="weight" type="number" step="0.1" max="10" placeholder="${esc(inh('weight'))}" value="${esc(v('weight'))}">`)}
        </div></div>
        <div class="sec"><h3>Sources</h3><div class="rows">
          ${row('live_input', 'Live input', `<select id="pf-live_input" data-f="live_input">${inputOptions(v('live_input'), 'None')}</select>`)}
          ${row('standby_input', 'Standby input', `<select id="pf-standby_input" data-f="standby_input">${inputOptions(v('standby_input'), `${standbyName(inh('standby_input'))} (${from('standby_input')})`)}</select>`)}
        </div></div>
        <div class="sec"><h3>Captions</h3><div class="rows">
          ${row('captions_from', 'From', `<select id="pf-captions_from" data-f="captions_from">${inheritOptions(v('captions_from'), named('captions_from', inh('captions_from')), from('captions_from'), CAPTIONS_FROM)}</select>`)}
          <div class="rows${ch('captions_services') ? ' is-changed' : ''}">${captions.editor(value(c, p, 'captions_services'), captionServicesOf(c, p))}</div>
        </div></div>
        <div class="sec"><h3>Audio</h3><div class="rows${ch('audio') ? ' is-changed' : ''}">
          ${audio.editor(value(c, p, 'audio'), audioInherited(c, p))}
        </div></div>
      </div>
      ${help.aside(INHERIT_INTRO)}
    </div>`;
}

/** One program's settings, WRT-style: sections with their labels, a help column. */
function drawForm(c, p) {
  const host = $('lineup-form');
  const id = p.id;
  $('lineup-crumb').innerHTML = `<a href="#lineup">Line-up</a> › Carrier ${esc(value(c, p, 'carrier'))} › ${esc(shown('virtual_channel', value(c, p, 'virtual_channel')) || id)}`;
  host.dataset.what = 'program';
  host.dataset.id = id;
  keepFocus(host, () => {
    host.innerHTML = formHtml(c, p);
  });
}

function updateNow() {
  const host = $('lineup-table');
  host.querySelectorAll('tr[data-id]').forEach((tr) => {
    const lp = liveProgram(tr.dataset.id);
    const el = tr.querySelector('.src');
    const html = lp ? nowHtml(lp) : null;
    if (el && html != null && el.innerHTML !== html) el.innerHTML = html;
  });
  if (view.page === 'inputs') inputsView.updateNow();
}

/** A program's source on the air, every one said (a blank read as data missing; owner's
 * walkthrough, 2026-12-08): `live`, `standby`, `slate`, `no input`, each `, forced` when a
 * person forced it; a program not on the air yet (new), none. */
export const nowWord = (lp) => {
  if (!lp) return '';
  const w = lp.source === 'none' ? 'no input' : lp.source;
  return lp.forced && lp.forced !== 'auto' ? `${w}, forced` : w;
};
/** Its mark: the slate red (off the air in effect), standby or a force amber, live plain. */
export const nowLevel = (lp) => (lp?.source === 'slate' ? 'bad' : lp?.source === 'standby' || (lp?.forced && lp.forced !== 'auto') ? 'warn' : '');
/** The word with its mark, as the On air column shows it. */
export const nowHtml = (lp) => stateWord(nowWord(lp), nowLevel(lp));

const FIELD_NAME = {
  virtual_channel: 'Channel', short_name: 'Name', carrier: 'Carrier', format: 'Format',
  max_kbps: 'Maximum bitrate', live_input: 'Live input', standby_input: 'Standby input',
  min_kbps: 'Minimum bitrate', long_name: 'Long name', source_id: 'Source ID', number: 'Program number',
  bind: 'Address', sender: 'Sender', app: 'Application', srt_buffer_ms: 'SRT latency', url: 'URL',
  max_variant_kbps: 'Max variant bitrate', path: 'Path', destination: 'Destination',
  tsid: 'TSID', plan: 'Plan', codec: 'Codec', weight: 'Weight', raster: 'Raster', aspect: 'Aspect', passthrough: 'Passthrough', captions_from: 'Captions from', captions_services: 'Caption services', subtitles: 'Subtitles', statmux: 'Statmux', level_dbmv: 'Output level', rf_module: 'RF module', decode: 'Decode', clock: 'Clock', mode: 'Mode', audio: 'Audio', '@added': 'Added', '@removed': 'Removed',
};
const UNIT = { srt_buffer_ms: ' ms' };

/** A pending change's value as the operator reads it. */
/** A value as the pages say it: a codec's or a captions source's name, else itself. */
const named = (f, v) => (f === 'codec' ? CODEC_NAME[v] ?? v : f === 'raster' ? RASTER_NAME[v] ?? v : f === 'aspect' ? ASPECT_NAME[v] ?? v : f === 'passthrough' ? (v === 'true' ? 'On' : 'Off') : f === 'captions_from' ? (CAPTIONS_FROM.find(([k]) => k === v)?.[1] ?? v) : v);

export function showValue(x, v, side = 'to') {
  if (x.what === 'statmux') return v === 'true' ? 'On' : 'Off';
  if (x.field === '@added' || x.field === '@removed') return v === '' ? '—' : v;
  // (a value not set there is said as what it takes instead; the pending list shows it gray)
  if (x.field === 'subtitles') return v === '' ? 'none' : subtitles.summary(JSON.parse(v));
  if (x.field === 'captions_services') {
    if (v !== '') return captions.summary(JSON.parse(v));
    const e = programs().find((y) => y.p.id === x.id);
    return captions.summary(e ? captionServicesOf(e.c, e.p, false).list : captions.DEFAULT);
  }
  if (x.field === 'audio') {
    if (v !== '') return audio.summary(JSON.parse(v));
    if (x.what === 'defaults') return 'as input';
    const e = programs().find((y) => y.p.id === x.id);
    const k = e && carriers().find((y) => y.id === value(e.c, e.p, 'carrier'));
    const inh = k?.c?.audio ?? (defValue('audio') ? JSON.parse(defValue('audio')) : null);
    return inh ? audio.summary(inh) : 'as input';
  }
  if (x.what === 'defaults' && v === '') {
    if (x.field === 'format') return '480i';
    if (x.field === 'max_kbps') return `${(Number(loaderDefault('max_kbps', defValue('format') || '480i')) / 1000).toFixed(1)} Mb/s`;
    return x.field === 'standby_input' ? 'slate' : 'none';
  }
  if (v === '') {
    if (x.what === 'program') {
      // (what a program inherits: its video's format and ceiling, its standby input)
      if (!['format', 'max_kbps', 'standby_input', 'codec', 'min_kbps', 'weight', 'raster', 'aspect', 'passthrough', 'captions_from'].includes(x.field)) return 'none';
      // (the From side: what the program runs with now, before a pending move)
      const inh = side === 'from' ? inheritedNow(x.id, x.field) : inherited(x.id, x.field);
      if (x.field === 'standby_input') return standbyName(inh);
      if (x.field === 'max_kbps' && inh) return `${(Number(inh) / 1000).toFixed(1)} Mb/s`;
      return named(x.field, shown(x.field, inh)) || 'none';
    }
    const d = x.what === 'carrier' ? carrierDefault(x.id, x.field) : INPUT_DEFAULT[x.field] ?? '';
    if (x.field === 'standby_input') return standbyName(d);
    if (x.field === 'tsid') return tsidName(d);
    return d ? (KBPS.has(x.field) ? `${(Number(d) / 1000).toFixed(1)} Mb/s` : `${d}${UNIT[x.field] ?? ''}`) : 'default';
  }
  if (KBPS.has(x.field)) return `${(Number(v) / 1000).toFixed(1)} Mb/s`;
  if (x.field === 'tsid') return tsidName(v);
  return `${named(x.field, v)}${UNIT[x.field] ?? ''}`;
}

/** A pending change's subject, as the pages name it. */
function subject(x) {
  switch (x.what) {
    case 'program': return programLabel(x.id);
    case 'input': return `Input ${x.id}`;
    case 'carrier': return `Carrier ${x.id}`;
    case 'inputs': return 'Inputs';
    case 'statmux': return 'Statmux';
    case 'defaults': return 'Defaults';
    default: return 'Modulator';
  }
}

export function drawPending() {
  const pend = pending();
  const { notes } = patch();
  const host = $('pending');
  if (!pend.length) {
    host.innerHTML = '<p class="quiet">No changes.</p>';
  } else {
    // (a value not set there, said as what it takes instead, is gray)
    const val = (x, v, side) => {
      const t = esc(showValue(x, v, side));
      return v === '' && !x.field.startsWith('@') && x.what !== 'statmux' ? `<span class="dim">${t}</span>` : t;
    };
    host.innerHTML = `<div class="scroll"><table class="t pend"><thead><tr><th scope="col">Item</th><th scope="col">Field</th><th scope="col">From</th><th scope="col">To</th></tr></thead><tbody>${pend.map((x) => `<tr><td>${esc(subject(x))}</td><td>${esc(FIELD_NAME[x.field] ?? x.field)}</td><td>${val(x, x.from, 'from')}</td><td>${val(x, x.to)}</td></tr>`).join('')}</tbody></table></div>${notes.map((n) => `<p class="note">${esc(n)}</p>`).join('')}`;
  }
  drawActions();
}

/**
 * Where the review of the pending changes stands (owner's walkthrough, 2026-12-08: Apply sat
 * disabled beside Check with nothing to say why). Review Changes runs the dry run and shows
 * the plan; the plan offers Apply, bound to exactly the patch reviewed (its signature, and the
 * line-up's ETag as If-Match):
 * - `none`: no review shown;
 * - `busy`: a review or an apply is under way;
 * - `ready`: the plan is the pending changes' as they are: Apply;
 * - `stale`: the changes differ from the reviewed plan: review again;
 * - `refused`: the review found errors or what needs a restart: no Apply.
 */
/** What a review's answer offers (`planned`: Apply), from the dry run's report. A change of
 * the line-up that does nothing on air (a carrier's format that each of its programs sets for
 * itself) is `unchanged` there and is still applied: Apply writes the line-up (owner's review,
 * 2026-12-08: such an edit could never be saved). A review that changes nothing offers none. */
export function reviewOutcome(a) {
  const r = a.body?.report;
  if (!a.ok || !r) return r?.result ?? 'refused';
  if (r.result === 'planned' || (r.result === 'unchanged' && r.changes?.length)) return 'planned';
  return r.result;
}

export function reviewState({ review, busy, n, checked, sig }) {
  if (!review) return 'none';
  if (busy) return 'busy';
  if (review.outcome !== 'planned') return 'refused';
  if (n === 0 || checked !== sig) return 'stale';
  return 'ready';
}

function drawActions() {
  const n = pending().length;
  const st = reviewState({ review: S.review, busy: S.busy, n, checked: S.checked, sig: S.review ? signature() : null });
  $('btn-check').disabled = n === 0 || S.busy;
  $('btn-check').textContent = st === 'stale' ? 'Review Again' : 'Review Changes';
  $('btn-discard').disabled = n === 0 || S.busy;
  $('btn-apply').hidden = st !== 'ready' && st !== 'busy';
  $('btn-apply').disabled = st !== 'ready';
  $('btn-review-close').hidden = st === 'none';
  $('btn-review-close').disabled = S.busy;
  $('review-stale').hidden = st !== 'stale';
  $('review-actions').hidden = st === 'none' || (st === 'busy' && !S.review);
}

/** "20.2 NEWS", as the operator knows a program. */
export function programLabel(id) {
  const lp = liveProgram(id);
  return lp ? `${lp.virtual_channel} ${lp.short_name}` : id;
}

/** A reload's change in the operator's terms: the program, input or carrier, and the field. */
function changeLabel(c) {
  const parts = c.key.split('.');
  const last = parts.pop().replace(/\[\]$/, '');
  // (a key of a table the pages name by its table: captions.from is "Captions from")
  const within = parts.pop();
  const field = (within === 'captions' && FIELD_NAME[`captions_${last}`]) || FIELD_NAME[last] || last.replace(/_/g, ' ');
  const at = c.path ?? [];
  if (!c.program && at[0] === 'input' && at.length >= 3) return `Input ${at[2]}: ${at.length > 3 ? field : c.change}`;
  // (a carrier changed whole: one the reload takes off and makes again)
  if (!c.program && at[0] === 'carrier' && at.length >= 2) return `Carrier ${at[1]}: ${at.length > 2 ? field : c.change === 'changed' ? 'restarted' : c.change}`;
  if (c.program) return `${programLabel(c.program)}: ${c.key.endsWith('program[]') ? `${c.change} (${c.url.split('/').slice(0, 2).join(' ')})` : field}`;
  if (at[0] === 'modulator_plan' && at[1] === 'rf_module' && at[2] != null) return `RF module ${at[2]}: ${at.length > 3 ? field.toLowerCase() : c.change}`;
  if (at[0] === 'modulator_plan') return `Modulator: ${field.toLowerCase()}`;
  return `${field}: ${c.change}`;
}

// ------------------------------------------------------------------ the report

function list(title, items) {
  if (!items || !items.length) return '';
  return `<div class="rep-h">${esc(title)}</div><ul class="rep-list">${items.map((i) => `<li>${i}</li>`).join('')}</ul>`;
}

/** A program's id at the start of a report's line, as the operator knows it ("20.2 NEWS"). */
const withLabel = (line) => line.replace(/^([^\s:]+):/, (m, id) => (liveProgram(id) || programs().some((e) => e.p.id === id) ? `${programLabel(id)}:` : m));

/**
 * A reload's actions in the operator's words (owner's walkthrough, 2026-12-08: "Would do
 * inputs? Would do modulator: no write? … this text is dreadful"): a step said as "Step 1:"
 * where there are several; what is the server's own bookkeeping left out (a step's reason, the
 * supervisor restarted, the plan taken, Stream Info compared); the modulator's writes said in
 * two lines, its slots and its RF settings; a program by its channel and name.
 */
export function actionWords(actions) {
  const out = [];
  const slots = new Map(); // step prefix → [slot texts]
  const rf = new Map();
  for (const raw of actions) {
    const m = raw.match(/^step (\d+) of (\d+): (.*)$/);
    const step = m && Number(m[2]) > 1 ? `Step ${m[1]}: ` : '';
    const line = m ? m[3] : raw;
    if (/^\(.*\)$/.test(line)) continue;
    if (/^modulator supervisor: restarts/.test(line) || line === 'modulator plan' || /^modulator: the supervisor at /.test(line) || /^modulator: Stream Info checked/.test(line)) continue;
    let w = line.match(/^modulator \(apply mode\): stream table write(?:, where the box differs)?: (.*)$/);
    if (w) {
      const s = w[1].replace(/^(slots? [\d, ]+): stream (?:udp|rtp):\/\/([^,]+), name (.*)$/i, '$1 $2 ($3)');
      if (!slots.has(step)) { slots.set(step, []); out.push({ step, slots: true }); }
      slots.get(step).push(s);
      continue;
    }
    w = line.match(/^modulator \(apply mode\): RF plan write(?:, where the box differs)?: (.*)$/);
    if (w) {
      if (!rf.has(step)) { rf.set(step, []); out.push({ step, rf: true }); }
      rf.get(step).push(w[1]);
      continue;
    }
    w = line.match(/^modulator \(report mode\): no write; (.*)$/);
    if (w) { out.push({ step, text: `Modulator (report mode, not written): ${w[1]}` }); continue; }
    if (line === 'tables (names, guide, ratings)') { out.push({ step, text: 'Channel names, guide and ratings updated' }); continue; }
    if (line === 'inputs') { out.push({ step, text: 'Inputs updated' }); continue; }
    const t = withLabel(line);
    out.push({ step, text: t.charAt(0).toUpperCase() + t.slice(1) });
  }
  return out.map((x) => {
    if (x.slots) return `${x.step}Modulator slots that differ from the plan: ${slots.get(x.step).join('; ')}`;
    if (x.rf) return `${x.step}Modulator RF settings that differ from the plan: ${rf.get(x.step).join('; ')}`;
    return `${x.step}${x.text}`;
  });
}

/** What a report's result says to the operator. */
const OUTCOME = { planned: 'Ready to apply', applied: 'Applied', started: 'Applying', unchanged: 'No changes', refused: 'Refused', invalid: 'Not valid', failed: 'Failed' };

/** The report's result in a word: a line-up change with nothing on air (`unchanged` with
 * changes) is ready to apply at review, and saved once applied. */
export function outcomeWord(r, what, written) {
  if (r.result === 'started' && r.steps) return `Applying, step ${r.steps.done + 1} of ${r.steps.of}`;
  if (r.result === 'unchanged' && r.changes?.length) return what === 'Review' ? 'Ready to apply' : written ? 'Saved' : OUTCOME.unchanged;
  return OUTCOME[r.result] ?? r.result;
}

/**
 * The report's "On the air": what viewers see first, a line for each change that does
 * something on air; then the changes that do nothing on air, in one line. A carrier the reload
 * makes anew is one of the changes (the server's report says it).
 */
export function onAir(changes) {
  const said = [];
  for (const c of changes) {
    const label = changeLabel(c);
    const same = said.find((x) => x.label === label && x.impact === c.impact);
    if (same) same.n += 1;
    else said.push({ label, impact: c.impact, n: 1 });
  }
  const quiet = (x) => /^nothing on air/.test(x.impact);
  const loud = said.filter((x) => !quiet(x));
  const calm = said.filter(quiet);
  const items = loud.map(({ label, impact, n }) => `<span>${esc(label)}${n > 1 ? ` ×${n}` : ''}</span><span class="sub">${esc(impact)}</span>`);
  if (calm.length) {
    const names = calm.map(({ label, n }) => `${label}${n > 1 ? ` ×${n}` : ''}`).join('; ');
    items.push(loud.length ? `<span class="dim">No effect on air: ${esc(names)}</span>` : `<span>Nothing goes off the air.</span><span class="sub">${esc(names)}</span>`);
  }
  return items;
}

/** Shows an answer of a write: its reload report as the API gives it, or its error. */
/** Where an error of the loader is, as the pages name it, from its key's path
 * (`/carrier/2/program/remote/video/max_kbps`: "Program remote, Maximum bitrate"): the person
 * using the pages never sees the file, so its line number says nothing to them. */
function whereOf(url) {
  const segs = (url ?? '').split('#').pop().split('/').filter(Boolean).map(decodeURIComponent);
  const out = [];
  for (let i = 0; i < segs.length; i++) {
    const k = segs[i];
    if (k === 'carrier' && segs[i + 1] != null) { out.push(`Carrier ${segs[++i]}`); continue; }
    if (k === 'program' && segs[i + 1] != null) { out.length = 0; out.push(`Program ${programLabel(segs[++i])}`); continue; }
    if (k === 'input' && segs[i + 2] != null) { out.push(`Input ${segs[i + 2]}`); i += 2; continue; }
    if (k === 'defaults') { out.push('Defaults'); continue; }
    if (FIELD_NAME[k]) out.push(FIELD_NAME[k]);
  }
  return out.join(', ');
}

/** A message of the loader in the pages' words: its keys by the fields' names. */
function inPageWords(m) {
  return String(m ?? '').replace(/\b(video\.)?([a-z_]+)\b/g, (w, _v, k) => (FIELD_NAME[k] && k.includes('_') ? FIELD_NAME[k] : w));
}

/** Shows an answer of a write in the review box: its reload report, or its error. `what`
 * names it (Review, Apply, New key); a review's box is titled Review, the others Result. */
export function report(a, what) {
  const host = $('report');
  $('review-box').hidden = false;
  $('review-h').textContent = what === 'Review' ? 'Review' : 'Result';
  const r = a.body?.report;
  if (!r) {
    host.innerHTML = `<div class="rep-head"><span class="outcome out-error">Refused</span><span class="rep-meta">${esc(what)}</span></div><p class="err">${esc(a.error)}</p>`;
    return;
  }
  const meta = [what, clock(r.at_unix * 1000)];
  if (r.id != null) meta.push(`reload ${r.id}`);
  const word = outcomeWord(r, what, a.body?.written);
  let html = `<div class="rep-head"><span class="outcome out-${esc(r.result)}">${esc(word)}</span><span class="rep-meta">${esc(meta.join(' · '))}</span></div>`;
  if (r.error && !r.errors.length) html += `<p class="err">${esc(r.error)}</p>`;
  html += list('Errors', r.errors.map((e) => `<span>${esc(inPageWords(e.message))}</span>${whereOf(e.url) ? `<span class="sub">${esc(whereOf(e.url))}</span>` : ''}`));
  html += list('Needs a restart', r.refusals.map((x) => `${esc(x.subject)}: ${esc(x.message)}`));
  // (what viewers see first, then what changes)
  html += list('On the air', onAir(r.changes));
  html += list(r.result === 'planned' ? 'Changes' : 'Done', actionWords(r.actions).map(esc));
  html += list('Still to do', actionWords(r.pending).map(esc));
  html += list('Waits for', r.waiting.map(esc));
  html += list(r.notes.length > 1 ? 'Notes' : 'Note', r.notes.map(esc));
  if (a.body.error) html += `<p class="err">${esc(a.body.error.message)}</p>`;
  host.innerHTML = html;
}

// ------------------------------------------------------------------ actions

/** Review Changes: the dry run of the pending changes, its plan shown with Apply. */
async function check() {
  const { ops } = patch();
  if (!ops.length) return;
  S.busy = true; drawActions();
  const sig = signature();
  const a = await call('PATCH', '/api/lineup?dry_run=1', { body: ops, type: 'application/json-patch+json' });
  S.busy = false;
  report(a, 'Review');
  // (a new push input's key is made by the review: read it again)
  inputsView.forget();
  const outcome = reviewOutcome(a);
  S.checked = outcome === 'planned' ? sig : null;
  S.review = { outcome };
  draw();
  $('review-box').scrollIntoView({ block: 'nearest' });
}

/** Closes the review: the pending changes stay. */
function closeReview() {
  S.review = null;
  S.checked = null;
  $('review-box').hidden = true;
  drawActions();
}

/** Forgets every pending change. */
function clearAll() {
  S.drafts.clear();
  S.added.input.clear();
  S.added.carrier.clear();
  S.removed.input.clear();
  S.removed.carrier.clear();
  S.added.program.clear();
  S.removed.program.clear();
  S.checked = null;
}

/** Apply: exactly the patch reviewed (its signature), on the line-up the review read (If-Match). */
async function apply() {
  const { ops } = patch();
  if (!ops.length || S.checked !== signature()) return;
  S.busy = true; drawActions();
  const a = await call('PATCH', '/api/lineup', {
    body: ops, type: 'application/json-patch+json', headers: S.etag ? { 'If-Match': quoted(S.etag) } : {},
  });
  // (the review is done with: what is shown now is the apply's result)
  S.review = null;
  report(a, 'Apply');
  if (a.status === 202) {
    const loc = a.headers.get('Location') || (a.body?.report?.id != null ? `/api/reloads/${a.body.report.id}` : null);
    if (loc) await follow(loc, a);
  }
  S.busy = false;
  S.checked = null;
  if (a.ok) {
    clearAll();
    await load();
  } else {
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
/** A module's keys a plan writes: modulation and channel plan, left out at the loader's
 * defaults (QAM-256 Annex B, STD). */
function modKeys(m) {
  const out = {};
  if (m?.modulation && m.modulation !== '256b') out.modulation = m.modulation;
  if (m?.channel_plan && m.channel_plan !== 'std') out.channel_plan = m.channel_plan;
  return out;
}

/** The modulator's plan in a few words: "40 dBmV, RF 2, 10, 6, 140". */
export function planSummary(p) {
  if (!p || p.level_dbmv == null) return 'none';
  const rf = p.rf ?? (p.rf_module ?? []).map((m) => m.first_rf_channel);
  const mods = p.mods ?? (p.rf_module ?? []).map((m) => ({ modulation: m.modulation ?? '256b', channel_plan: m.channel_plan ?? 'std' }));
  // (a module's modulation and channel plan said where they are not QAM-256 and STD)
  const odd = mods.map((m, i) => (m.modulation !== '256b' || m.channel_plan !== 'std' ? `module ${i + 1} ${m.modulation === '64b' ? 'QAM-64' : 'QAM-256'} ${m.channel_plan.toUpperCase()}` : null)).filter(Boolean);
  return `${p.level_dbmv} dBmV, RF ${rf.join(', ')}${odd.length ? `; ${odd.join(', ')}` : ''}`;
}

/** Stages the modulator's plan (`{level_dbmv, rf: [4 first channels], mode}`); the lineup's
 * own plan again takes the draft back. */
export function stagePlan(p) {
  const L = S.lineup?.modulator_plan;
  const same = L && planSummary(L) === planSummary(p);
  if (same) S.drafts.delete('@plan');
  else S.drafts.set('@plan', JSON.stringify(p));
  S.checked = null;
  drawPending();
}
export const stagedPlan = () => (S.drafts.has('@plan') ? JSON.parse(S.drafts.get('@plan')) : null);
export const stagedMode = () => (S.drafts.has('@mode') ? S.drafts.get('@mode') : null);

/** Stages what is typed in the focused field before a redraw replaces it: its change fires
 * only as it is left, and a value put back into the new field by code fires none. */
function flushActive() {
  const a = document.activeElement;
  const f = a?.dataset?.f;
  const host = a?.closest?.('[data-what]');
  if (!f || !host || !$('page-lineup').contains(a) || a.tagName === 'SELECT') return;
  if (a.value === a.defaultValue) return;
  stage(host.dataset.what, host.dataset.id, f, a.value);
  a.defaultValue = a.value;
}

/** [`draw`] once focus has gone where the person put it, and that field (by its id) keeps
 * the focus, what is typed in it and the cursor. A change fires as a field is left, before
 * the next one has focus: drawing at once replaced the next field under the person, and what
 * they typed went nowhere (the third walkthrough). */
function drawKeepingFocus() {
  setTimeout(() => {
    flushActive();
    const a = document.activeElement;
    const keep = a?.id && $('page-lineup').contains(a)
      ? { id: a.id, value: a.value, start: a.selectionStart, end: a.selectionEnd }
      : null;
    draw();
    if (!keep) return;
    const n = document.getElementById(keep.id);
    if (!n || n === a) return;
    if (n.tagName === 'INPUT' && keep.value != null && n.value !== keep.value) n.value = keep.value;
    n.focus();
    try { if (keep.start != null) n.setSelectionRange(keep.start, keep.end); } catch { /* not a text field */ }
  }, 0);
}

export function bind() {
  const page = $('page-lineup');
  page.addEventListener('change', (e) => {
    const t = e.target;
    const host = t.closest('[data-what]');
    if (!host) return;
    if (t.dataset.audK) {
      // (a track's field: the whole list is the value)
      const list = audio.read(t.closest('.aud'), audioDraft(host));
      stage(host.dataset.what, host.dataset.id, 'audio', JSON.stringify(list));
      drawKeepingFocus();
      return;
    }
    if (t.dataset.capK) {
      // (a caption service's field: the whole list is the value)
      const list = captions.read(t.closest('.caps'));
      stage(host.dataset.what, host.dataset.id, 'captions_services', JSON.stringify(list));
      drawKeepingFocus();
      return;
    }
    if (t.dataset.subK) {
      // (a subtitle file's field: the whole list is the value)
      const list = subtitles.read(t.closest('.subs'));
      stage(host.dataset.what, host.dataset.id, 'subtitles', list.length ? JSON.stringify(list) : '');
      drawKeepingFocus();
      return;
    }
    const f = t.dataset.f;
    if (!f) return;
    stage(host.dataset.what, host.dataset.id, f, t.value);
    drawKeepingFocus();
  });
  page.addEventListener('click', (e) => {
    const b = e.target.closest('[data-cap-own], [data-cap-add], [data-cap-del], [data-cap-inherit]');
    if (!b) return;
    const host = b.closest('[data-what]');
    const e2 = programs().find((x) => x.p.id === host.dataset.id);
    let list = b.dataset.capOwn != null
      ? (e2 ? captionServicesOf(e2.c, e2.p).list : captions.DEFAULT).map((s) => ({ ...s }))
      : captions.read(b.closest('.caps'));
    if (b.dataset.capAdd != null) list = [...list, { language: 'eng' }].slice(0, captions.MOST);
    else if (b.dataset.capDel != null) list = list.filter((_, i) => i !== Number(b.dataset.capDel));
    else if (b.dataset.capInherit != null) list = null;
    stage(host.dataset.what, host.dataset.id, 'captions_services', list == null ? '' : JSON.stringify(list));
    draw();
  });
  page.addEventListener('click', (e) => {
    const b = e.target.closest('[data-sub-add], [data-sub-del]');
    if (!b) return;
    const host = b.closest('[data-what]');
    let list = subtitles.read(b.closest('.subs'));
    if (b.dataset.subAdd != null) list = [...list, { path: '' }];
    else list = list.filter((_, i) => i !== Number(b.dataset.subDel));
    stage(host.dataset.what, host.dataset.id, 'subtitles', list.length ? JSON.stringify(list) : '');
    draw();
  });
  page.addEventListener('click', (e) => {
    const b = e.target.closest('[data-audio-own], [data-audio-add], [data-audio-del], [data-audio-inherit]');
    if (!b) return;
    const host = b.closest('[data-what]');
    let list = audioDraft(host);
    if (b.dataset.audioOwn != null) {
      const e2 = programs().find((x) => x.p.id === host.dataset.id);
      const inh = e2 ? audioOf(e2.c, e2.p).list : [];
      list = inh.length ? inh.map((t) => ({ ...t })) : [{ ...audio.NEW_TRACK }];
    } else if (b.dataset.audioAdd != null) {
      list = [...list, { ...audio.NEW_TRACK }].slice(0, audio.MOST);
    } else if (b.dataset.audioDel != null) {
      list = list.filter((_, i) => i !== Number(b.dataset.audioDel));
    } else {
      list = null;
    }
    // (no own list: the program inherits; the plant's defaults with none have none)
    const v = list == null || (host.dataset.what === 'defaults' && !list.length) ? '' : JSON.stringify(list);
    stage(host.dataset.what, host.dataset.id, 'audio', v);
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
      const added = S.added[what];
      if (added.has(id)) {
        added.delete(id);
        dropDrafts(`${what[0]}:${id}|`);
      } else {
        S.removed[what].add(id);
      }
    } else {
      S.removed[what].delete(b.dataset.restore);
    }
    S.checked = null;
    draw();
  });
  inputsView.bind();
  carriersView.bind();
  $('ap-form').addEventListener('submit', (e) => {
    e.preventDefault();
    const err = addProgram($('ap-carrier').value, $('ap-id').value);
    $('ap-err').hidden = !err;
    $('ap-err').textContent = err ?? '';
    if (err) return;
    const id = $('ap-id').value.trim();
    $('ap-id').value = '';
    location.hash = `lineup/${encodeURIComponent(id)}`;
  });
  $('btn-check').addEventListener('click', check);
  $('btn-apply').addEventListener('click', apply);
  $('btn-discard').addEventListener('click', () => { clearAll(); closeReview(); draw(); });
  $('btn-review-close').addEventListener('click', closeReview);
  $('btn-reread').addEventListener('click', () => { S.checked = null; load(); });
}

export function hasLineup() { return S.lineup != null; }

/** The form of program `id` as it is drawn (the editor's tests read it). */
export function programFormHtml(id) {
  const e = programs().find((x) => x.p.id === id);
  return formHtml(e.c, e.p);
}

/** The form of input `id` as it is drawn (the editor's tests read it). */
export function inputFormHtml(id) {
  return inputsView.formHtml(inputs().find((x) => x.id === id));
}
