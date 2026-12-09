// The Status page: the plant, the encoder, each carrier with its programs, the inputs
// (GET /api/live). The alarms and the events are main.js's.

import { captionsWord, esc, mbps, pct, stateWord } from './fmt.js';
import * as viewer from './viewer.js';

/** An input's kind as the Inputs page names it (the live document's names are the server's). */
const KIND = { rtmp: 'RTMP', srt: 'SRT', ts_udp: 'UDP/RTP', hls: 'HLS', file: 'File' };

/** A TSID as every page says it: decimal, as it is entered, with its hex (the PAT's). */
const tsidName = (n) => `${n} (0x${Number(n).toString(16).padStart(4, '0')})`;

const $ = (id) => document.getElementById(id);
const KEYS = 6;

/** Carrier boxes by id, with their rows, kept while the carrier's programs stay the same. */
const units = new Map();
let shape = '';

/** A carrier's box: its title, the bar, the key, and one row per program. */
function build(carriers) {
  const host = $('carriers');
  host.textContent = '';
  units.clear();
  for (const c of carriers) {
    const u = document.createElement('section');
    u.className = 'box';
    u.setAttribute('aria-label', `Carrier ${c.id}`);
    const said = [
      c.rf_channel != null ? `RF ${c.rf_channel}` : null,
      `${mbps(c.rate_bps)} Mb/s`,
      `TSID ${tsidName(c.tsid)}`,
      c.destination,
    ].filter(Boolean).join(' · ');
    const key = c.programs.map((p, i) => `<span><span class="sq k${(i % KEYS) + 1}" aria-hidden="true"></span>${esc(p.virtual_channel)}</span>`).join('');
    u.innerHTML = `<h2>Carrier ${c.id}<span>${esc(said)}</span></h2>
      <div class="bar" role="img"></div>
      <div class="legend">${key}<span><span class="sq kx" aria-hidden="true"></span>audio + tables <b class="f-aux">—</b></span><span><span class="sq k0" aria-hidden="true"></span>null <b class="f-null">—</b></span><span class="f-pool"></span></div>
      <div class="scroll"><table class="t car">
        <colgroup><col class="c-ch"><col class="c-nm"><col class="c-fm"><col class="c-src"><col class="c-cc"><col class="c-r"><col class="c-g"><col class="c-mx"><col class="c-w"></colgroup>
        <thead><tr><th scope="col">Channel</th><th scope="col">Name</th><th scope="col">Format</th><th scope="col">Source</th><th scope="col">Captions</th><th scope="col" class="n">Rate Mb/s</th><th scope="col" class="n">Granted</th><th scope="col" class="n">Max</th><th scope="col"><span class="vh">Watch</span></th></tr></thead>
        <tbody></tbody></table></div>`;
    const bar = u.querySelector('.bar');
    const segs = c.programs.map((p, i) => {
      const s = document.createElement('i');
      s.className = `k${(i % KEYS) + 1}`;
      bar.appendChild(s);
      return s;
    });
    const aux = document.createElement('i');
    aux.className = 'kx';
    bar.appendChild(aux);
    const body = u.querySelector('tbody');
    const rows = c.programs.map((p, i) => {
      const tr = document.createElement('tr');
      tr.innerHTML = `<td><span class="sq k${(i % KEYS) + 1}" aria-hidden="true"></span>${esc(p.virtual_channel)}</td><td>${esc(p.short_name)}</td>
        <td class="fmt"></td><td class="src"></td><td class="cc"></td><td class="n r num-live"></td><td class="n g num-live"></td>
        <td class="n" title="minimum ${mbps(p.min_bps)} Mb/s">${mbps(p.max_bps)}</td><td>${viewer.button(p.id, `${p.virtual_channel} ${p.short_name}`)}</td>`;
      body.appendChild(tr);
      return { id: p.id, tr };
    });
    host.appendChild(u);
    units.set(c.id, { u, bar, segs, aux, rows });
  }
}

/** Draws the carriers again from the last live document (the Watch controls changed). */
export function rebuild() {
  shape = '';
}

/** A meter: `frac` of its width, amber from `warn`, red from `bad`. */
function meter(id, frac, warn, bad) {
  const el = $(id);
  el.firstElementChild.style.width = `${Math.round(Math.max(0, Math.min(1, frac ?? 0)) * 100)}%`;
  el.classList.toggle('is-warn', frac != null && warn != null && frac >= warn && !(bad != null && frac >= bad));
  el.classList.toggle('is-bad', frac != null && bad != null && frac >= bad);
  el.setAttribute('aria-label', frac == null ? 'not known' : pct(frac));
}

/** Says a value, marked as not normal (`is-warn`, `is-bad`: its color and lamp) or not. */
function say(id, text, cls = '') {
  const el = $(id);
  const html = stateWord(text, cls === 'is-warn' ? 'warn' : cls === 'is-bad' ? 'bad' : '');
  if (el.innerHTML !== html) el.innerHTML = html;
  const c = cls === 'is-warn' || cls === 'is-bad' ? '' : cls;
  if (el.className !== c) el.className = c;
}

/** The modulator's word on the Status page (modulator.js's summary). */
export function modulatorSaid(s) {
  say('pl-mod', s.text, s.cls);
}

/** Draws the live document; `stale` dims the numbers (main.js). */
export function draw(live) {
  const g = live.gpu;
  meter('b-tick', g.tick_use, 0.8, g.late_at ?? 0.85);
  say('n-tick', pct(g.tick_use));
  meter('b-red', g.reduced_share, 0.5);
  say('n-red', pct(g.reduced_share));
  const dec = g.decoder_card_use_percent;
  meter('b-dec', dec == null ? null : dec / 100, 0.92);
  say('n-dec', dec == null ? 'not reported' : `${dec} %`);
  say('n-late', pct(g.late_share, 1), g.late_share ? 'is-warn' : '');
  say('n-gup', g.given_up ? `${g.given_up} in 2 s` : 'none', g.given_up ? 'is-bad' : '');

  const progs = live.carriers.flatMap((c) => c.programs);
  const stepped = progs.filter((p) => p.rung > 0).length;
  say('n-step', stepped ? `${stepped} program${stepped > 1 ? 's' : ''}` : 'none', stepped ? 'is-warn' : '');
  say('pl-progs', String(progs.length));
  const off = progs.filter((p) => p.source !== 'live' && p.source !== 'none').length;
  say('pl-off', off ? String(off) : 'none', off ? 'is-warn' : '');
  say('pl-gen', live.generation == null ? '—' : String(live.generation));

  const sig = JSON.stringify(live.carriers.map((c) => [c.id, c.rf_channel, c.rate_bps, c.tsid, c.destination, c.programs.map((p) => [p.id, p.number, p.virtual_channel, p.short_name, p.max_bps, p.min_bps])]));
  if (sig !== shape) { shape = sig; build(live.carriers); }
  let out = 0;
  for (const c of live.carriers) {
    const e = units.get(c.id);
    if (!e) continue;
    // the bar, to scale: each program's rate in its key color, audio and tables gray, null white
    const share = (b) => `${Math.max(0, Math.min(100, (b / c.rate_bps) * 100)).toFixed(2)}%`;
    c.programs.forEach((p, i) => { e.segs[i].style.width = share(p.produced_bps ?? p.granted_bps ?? 0); });
    const aux = (c.audio_bps ?? 0) + (c.tables_bps ?? 0);
    e.aux.style.width = share(aux);
    const used = c.null_share == null ? null : 1 - c.null_share;
    e.bar.setAttribute('aria-label', `Carrier ${c.id}: ${pct(used, 1)} filled, null ${pct(c.null_share, 1)}`);
    e.u.querySelector('.f-aux').textContent = mbps(aux);
    e.u.querySelector('.f-null').textContent = c.null_share == null ? '—' : `${mbps(c.null_share * c.rate_bps)} (${pct(c.null_share, 1)})`;
    e.u.querySelector('.f-pool').textContent = c.statmux && c.pool_bps != null ? `pool ${mbps(c.pool_bps)}` : '';
    if (used != null) out += used * c.rate_bps;
    for (const r of e.rows) {
      const p = c.programs.find((x) => x.id === r.id);
      if (!p) continue;
      const fmt = r.tr.querySelector('.fmt');
      const codec = p.codec === 'h264' ? ' H.264' : '';
      // (a step-down: the format on the air, marked, and the configured one beside it)
      const f = p.rung > 0
        ? `<span class="is-warn">${esc(p.format)}</span>${codec} <span class="dim">(${esc(p.formats[0])})</span>`
        : `${esc(p.format)}${codec}`;
      if (fmt.innerHTML !== f) fmt.innerHTML = f;
      const src = r.tr.querySelector('.src');
      const word = p.forced !== 'auto' ? `${p.source}, forced` : p.source === 'live' || p.source === 'none' ? (p.source === 'none' ? '—' : 'live') : p.source;
      const html = stateWord(word, p.source === 'slate' ? 'bad' : p.source === 'standby' || p.forced !== 'auto' ? 'warn' : '');
      if (src.innerHTML !== html) src.innerHTML = html;
      const cc = r.tr.querySelector('.cc');
      const cw = captionsWord(p);
      if (cc.textContent !== cw) cc.textContent = cw;
      const rate = p.produced_bps ?? p.granted_bps;
      const rc = r.tr.querySelector('td.r');
      rc.textContent = mbps(rate);
      rc.title = p.complexity != null ? `statmux complexity ${(p.complexity / 1e6).toFixed(1)} M` : '';
      r.tr.querySelector('td.g').textContent = mbps(p.granted_bps);
    }
  }
  $('ro-out').textContent = `${(out / 1e6).toFixed(1)} Mb/s`;
  // (the Inputs page's words: an input no program uses does not run)
  const named = (id) => progs.some((p) => p.live_input === id || p.standby_input === id);
  const ins = live.inputs.map((i) => {
    const st = !named(i.id) ? 'unused' : i.present === false ? stateWord('away', 'warn') : i.present == null ? 'starting' : 'delivering';
    return `<tr><td>${esc(i.id)}</td><td>${esc(KIND[i.kind] ?? i.kind)}</td><td>${st}</td></tr>`;
  }).join('');
  if ($('inputs').innerHTML !== ins) $('inputs').innerHTML = ins;
}
