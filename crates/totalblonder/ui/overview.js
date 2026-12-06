// The plant overview: the GPU, the carriers with their programs, the inputs (GET /api/live).

import { esc, mbps, pct, ladder, light, zone, reducedMotion } from './fmt.js';

const $ = (id) => document.getElementById(id);
const FILL_SEGS = 64;
const RATE_SEGS = 32;

const gpu = {
  tick: ladder($('lad-tick'), 40, 34),
  red: ladder($('lad-red'), 40),
  dec: ladder($('lad-dec'), 40),
};

/** Carrier units by id, with their rows, kept while the carrier's programs stay the same. */
const units = new Map();
let shape = '';

function build(carriers) {
  const host = $('carriers');
  host.textContent = '';
  units.clear();
  for (const c of carriers) {
    const u = document.createElement('article');
    u.className = 'unit';
    u.setAttribute('aria-label', `Carrier ${c.id}`);
    const rf = c.rf_channel != null ? `RF ch ${c.rf_channel}` : 'no RF plan';
    u.innerHTML = `<div class="unit-head"><h2>Carrier ${c.id}</h2><span class="silk">${esc(rf)}</span><span class="model">TSID 0x${c.tsid.toString(16).padStart(4, '0')}</span></div>
      <div class="car">
        <div class="car-id"><span class="big">${c.id}<small>of 16</small></span>
          <dl><dt>slot</dt><dd>${c.id}</dd><dt>RF</dt><dd>${esc(c.rf_channel ?? '—')}</dd><dt>rate</dt><dd>${mbps(c.rate_bps, 3)} Mbit/s</dd><dt>out</dt><dd>${esc(c.destination)}</dd><dt>statmux</dt><dd>${c.statmux ? 'on' : 'off'}</dd></dl></div>
        <div class="car-main">
          <div class="fill"><div class="silk">Carrier fill · ${mbps(c.rate_bps, 1)} Mbit/s</div><div class="ladder fill-lad" role="img"></div>
            <div class="fill-cap"><span>committed <b class="f-com">—</b></span><span>pool <b class="f-pool">—</b></span><span>audio + tables <b class="f-aux">—</b></span><span>null <b class="f-null">—</b></span></div></div>
          <div class="progs"></div>
        </div></div>`;
    const progs = u.querySelector('.progs');
    const rows = c.programs.map((p, i) => {
      const row = document.createElement('div');
      row.className = `prog pc${(i % 6) + 1}`;
      row.innerHTML = `<span class="src-lamp" role="img"></span><span class="vc">${esc(p.virtual_channel)}</span>
        <span class="nm">${esc(p.short_name)}<small><span class="fmt"></span><span class="tags"></span></small></span>
        <div class="ladder" role="meter" aria-label="${esc(p.short_name)} rate" aria-valuemin="0" aria-valuemax="${Math.round(p.max_bps / 1000)}"></div>
        <span class="rate"><span class="r">—</span><small>/ ${mbps(p.max_bps, 1)} Mb/s</small><span class="cx"></span></span>`;
      progs.appendChild(row);
      const segs = ladder(row.querySelector('.ladder'), RATE_SEGS, Math.round((p.min_bps / p.max_bps) * RATE_SEGS));
      return { id: p.id, row, segs, shown: null, target: null };
    });
    host.appendChild(u);
    units.set(c.id, { u, fill: ladder(u.querySelector('.fill-lad'), FILL_SEGS), rows });
  }
}

/** Draws the live document; `stale` dims the meters. */
export function draw(live, stale) {
  const g = live.gpu;
  $('gpu-name').textContent = g.device;
  light(gpu.tick, g.tick_use, zone(g.late_at));
  $('n-tick').textContent = pct(g.tick_use);
  $('lad-tick').setAttribute('aria-valuenow', Math.round((g.tick_use ?? 0) * 100));
  light(gpu.red, g.reduced_share, () => 'z-warn');
  $('n-red').textContent = pct(g.reduced_share);
  $('lad-red').setAttribute('aria-valuenow', Math.round((g.reduced_share ?? 0) * 100));
  const dec = g.decoder_card_use_percent;
  light(gpu.dec, dec == null ? null : dec / 100, zone(0.92));
  $('n-dec').textContent = dec == null ? '—' : `${dec} %`;
  $('lad-dec').setAttribute('aria-valuenow', dec ?? 0);
  const late = g.late_share ? ` Late ticks now: ${pct(g.late_share, 1)}.` : '';
  const lost = g.given_up ? ` Pictures given up in 2 s: ${g.given_up}.` : '';
  $('gpu-note').textContent = `Tick use is the share of the time the video ticks take. The mark is where a tick is late (${pct(g.late_at)} of its period); the encoder then codes with less effort, then gives pictures up.${late}${lost}`;

  const sig = JSON.stringify(live.carriers.map((c) => [c.id, c.rf_channel, c.programs.map((p) => [p.id, p.virtual_channel, p.short_name, p.max_bps, p.min_bps])]));
  if (sig !== shape) { shape = sig; build(live.carriers); }
  let out = 0;
  for (const c of live.carriers) {
    const e = units.get(c.id);
    if (!e) continue;
    // the fill: each program's share in its color, audio and tables gray, then null unlit
    const used = c.null_share == null ? null : 1 - c.null_share;
    const parts = c.programs.map((p, i) => [p.produced_bps ?? p.granted_bps ?? 0, `pc${(i % 6) + 1}`]);
    const aux = (c.audio_bps ?? 0) + (c.tables_bps ?? 0);
    parts.push([aux, 'aux']);
    const sum = parts.reduce((s, [b]) => s + b, 0);
    const litSegs = used == null ? 0 : Math.round(used * FILL_SEGS);
    let acc = 0;
    const bounds = parts.map(([b, cls]) => { acc += b; return [sum ? (acc / sum) * litSegs : 0, cls]; });
    e.fill.forEach((s, i) => {
      const b = bounds.find(([edge]) => i + 0.5 <= edge);
      s.className = b && i < litSegs ? `on ${b[1]}` : '';
    });
    e.u.querySelector('.fill-lad').setAttribute('aria-label', `Carrier ${c.id}: ${pct(used, 1)} filled, null ${pct(c.null_share, 1)}`);
    e.u.querySelector('.fill-lad').classList.toggle('is-stale', stale);
    e.u.querySelector('.f-com').textContent = c.committed_bps == null ? '—' : `${mbps(c.committed_bps)} Mbit/s`;
    e.u.querySelector('.f-pool').textContent = c.pool_bps == null ? '—' : `${mbps(c.pool_bps)} Mbit/s`;
    e.u.querySelector('.f-aux').textContent = `${mbps(aux)} Mbit/s`;
    e.u.querySelector('.f-null').textContent = pct(c.null_share, 1);
    if (used != null) out += used * c.rate_bps;
    for (const r of e.rows) {
      const p = c.programs.find((x) => x.id === r.id);
      if (!p) continue;
      r.row.classList.remove('src-live', 'src-standby', 'src-slate', 'src-none');
      r.row.classList.add(`src-${p.source}`);
      r.row.querySelector('.src-lamp').setAttribute('aria-label', `source: ${p.source}`);
      r.row.querySelector('.fmt').textContent = `${p.format}${p.codec === 'h264' ? ' · H.264' : ''}`;
      const tags = [];
      if (p.rung > 0) tags.push(`<span class="tag warn">${esc(p.formats[0])} → ${esc(p.format)}</span>`);
      if (p.source === 'standby' || p.source === 'slate') tags.push(`<span class="tag">${p.source}</span>`);
      if (p.forced !== 'auto') tags.push(`<span class="tag warn">forced ${p.forced}</span>`);
      const t = tags.join('');
      const th = r.row.querySelector('.tags');
      if (th.innerHTML !== t) th.innerHTML = t;
      const rate = p.produced_bps ?? p.granted_bps;
      light(r.segs, rate == null ? null : rate / p.max_bps);
      r.row.querySelector('.ladder').setAttribute('aria-valuenow', Math.round((rate ?? 0) / 1000));
      r.row.querySelector('.ladder').classList.toggle('is-stale', stale);
      r.row.querySelector('.cx').textContent = [
        p.granted_bps != null ? `grant ${mbps(p.granted_bps)}` : null,
        p.complexity != null ? `C ${(p.complexity / 1e6).toFixed(1)} M` : null,
      ].filter(Boolean).join(' · ');
      r.target = rate;
      if (r.shown == null || reducedMotion()) r.shown = rate;
    }
  }
  $('ro-out').textContent = `${(out / 1e6).toFixed(1)} Mb/s`;
  const ins = live.inputs.map((i) => {
    const cls = i.present === true ? 'in-yes' : i.present === false ? 'in-no' : '';
    const word = i.present === true ? 'delivering' : i.present === false ? 'AWAY' : 'not used';
    return `<li class="${cls}">${esc(i.id)} <span class="sub">${esc(i.kind)} · ${word}</span></li>`;
  }).join('');
  if ($('inputs').innerHTML !== ins) $('inputs').innerHTML = ins;
}

/** Numbers glide toward their newest value between polls. */
export function glide() {
  const still = reducedMotion();
  for (const { rows } of units.values()) {
    for (const r of rows) {
      if (r.target == null) { r.row.querySelector('.r').textContent = '—'; continue; }
      r.shown = still || r.shown == null ? r.target : r.shown + (r.target - r.shown) * 0.12;
      r.row.querySelector('.r').textContent = (r.shown / 1e6).toFixed(2);
    }
  }
  requestAnimationFrame(glide);
}

