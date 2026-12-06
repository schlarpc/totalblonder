// The modulator (SPEC §13.7.1, GET /api/modulator): its 16 slots desired against observed,
// the drift, the mode (a line-up change: modulator_plan.mode, staged with the edits), pause and
// resume (POST /api/modulator/pause, /resume: at once).

import { call, Polled } from './api.js';
import { esc, mbps, duration } from './fmt.js';
import { stageMode, stagedMode } from './lineup.js';

const $ = (id) => document.getElementById(id);
const dev = new Polled('/api/modulator');
let lastDrift = ''; // (compared as made: a <details> opened by a person stays open)
const LABEL = { in_sync: 'in sync', drift: 'drift · correcting', held: 'drift · held back', not_read: 'not read yet' };

export async function poll() {
  const a = await dev.poll();
  if (!a) return;
  if (a.status === 404) {
    $('dev-on').hidden = true;
    $('dev-off').hidden = false;
    $('dev-off').textContent = `${a.error} (GET /api/modulator)`;
    $('dev-meta').textContent = 'off';
    return;
  }
  if (!a.ok && a.status !== 304) { showErr(`GET /api/modulator: ${a.error}`); return; }
  $('dev-on').hidden = false;
  $('dev-off').hidden = true;
  if (a.status !== 304) showErr(null);
  draw(dev.body);
}

function showErr(t) {
  $('dev-err').hidden = !t;
  $('dev-err').textContent = t ?? '';
}

const url = (u) => (u ? u.replace(/^udp:\/\//i, '') : 'empty');

function draw(d) {
  if (!d) return;
  $('dev-meta').textContent = `${d.base_url}`;
  const sup = $('dev-sup');
  sup.textContent = d.paused ? `paused ${duration(d.paused_left_s)}` : d.reachable ? `${d.mode}` : 'unreachable';
  sup.className = `v ${d.paused ? 'is-warn' : d.reachable ? 'is-ok' : 'is-bad'}`;
  $('dev-age').textContent = d.read_age_s == null ? 'never' : `${duration(d.read_age_s)} ago`;
  $('dev-drift').textContent = d.drift.length;
  $('dev-drift').className = `v ${d.drift.length ? 'is-warn' : 'is-ok'}`;
  $('dev-writes').textContent = `${d.writes.stream_table} · ${d.writes.rf_plan}`;
  $('dev-writes').parentElement.title = 'stream table · RF plan';
  $('dev-level').textContent = `${d.level_dbmv} dBmV`;
  $('dev-temp').textContent = d.temperature_tenths_f == null ? '—' : `${(d.temperature_tenths_f / 10).toFixed(1)} °F`;
  const staged = stagedMode();
  for (const m of ['report', 'apply']) {
    const b = $(`mode-${m}`);
    const on = (staged ?? d.mode) === m;
    b.setAttribute('aria-pressed', String(on));
    b.classList.toggle('is-on', on);
    b.title = staged && staged === m ? 'staged: check and apply it under Pending' : '';
  }
  const pb = $('btn-pause');
  pb.textContent = d.paused ? 'Resume' : 'Pause 30 min';
  pb.classList.toggle('is-on', d.paused);
  const held = [];
  if (d.halted) held.push(`Writes stopped: ${d.halted}`);
  if (d.held_back.stream_table) held.push(`Stream table: ${d.held_back.stream_table}`);
  if (d.held_back.rf_plan) held.push(`RF plan: ${d.held_back.rf_plan}`);
  if (d.alarms.length) held.push(`Supervisor alarms: ${d.alarms.join(', ')}`);
  $('dev-held').textContent = held.join(' · ');
  const html = d.rf_modules.map((m) => {
    const lock = m.locked == null ? ['is-unknown', 'not read'] : m.locked ? ['is-locked', 'locked'] : ['is-unlocked', 'NOT LOCKED'];
    const slots = d.slots.filter((s) => Math.ceil(s.slot / 4) === m.module);
    return `<section class="rfm" aria-label="RF module ${m.module}">
      <header class="rfm-head"><span class="rfm-name">RF module ${m.module}</span><span class="rfm-meta">ch ${slots.map((s) => s.rf_channel).join(', ')} · carriers on ${m.carriers_on.map((x) => (x ? 'I' : 'O')).join('')}</span><span class="lock ${lock[0]}">${lock[1]}</span></header>
      <div class="slots">${slots.map((s) => {
        const des = s.desired ? `${s.desired.name || '—'} ${url(s.desired.url)}${s.desired.on ? '' : ' (off)'}` : '—';
        const obs = s.observed ? `${s.observed.name || '—'} ${url(s.observed.url)}${s.observed.on ? '' : ' (off)'}` : 'not read';
        const input = s.observed ? (s.observed.input === 'present' ? `${mbps(s.observed.bitrate_bps)} Mbit/s` : s.observed.input.replace('_', ' ')) : '—';
        return `<div class="slot st-${s.state}${d.paused ? ' is-stale' : ''}">
          <div class="slot-top"><span class="slot-n">Slot ${s.slot}</span><span class="slot-rf">RF ${s.rf_channel}</span></div>
          <span class="slot-state">${esc(LABEL[s.state] ?? s.state)}</span>
          <dl class="slot-dl">
            <div><dt>desired</dt><dd>${esc(des)}</dd></div>
            <div class="${s.drift.length ? 'is-diff' : ''}"><dt>observed</dt><dd>${esc(obs)}</dd></div>
            <div><dt>input</dt><dd class="num">${esc(input)}</dd></div>
          </dl>
        </div>`;
      }).join('')}</div></section>`;
  }).join('');
  if ($('slots').innerHTML !== html) $('slots').innerHTML = html;
  const next = d.paused ? 'paused: not written' : d.mode === 'report' ? 'report mode: not written' : d.held_back.stream_table ? 'held back' : 'apply corrects it';
  const dl = d.drift.map((x) => `<li>${esc(x.what)}: the box has ${esc(x.observed || 'nothing')}, the plan says ${esc(x.expected || 'nothing')} · ${esc(x.form === 'rf_plan' && d.held_back.rf_plan ? 'held back' : next)}</li>`).join('');
  const folded = d.drift.length > 6
    ? `<li class="fold"><details><summary>${d.drift.length} drift items</summary><ul class="drift-list">${dl}</ul></details></li>`
    : dl;
  if (lastDrift !== folded) { lastDrift = folded; $('drift').innerHTML = folded; }
}

export function bind(redrawPending) {
  for (const m of ['report', 'apply']) {
    $(`mode-${m}`).addEventListener('click', () => {
      stageMode(m);
      redrawPending();
      draw(dev.body);
    });
  }
  $('btn-pause').addEventListener('click', async () => {
    const paused = dev.body?.paused;
    const b = $('btn-pause');
    b.disabled = true;
    const a = await call('POST', paused ? '/api/modulator/resume' : '/api/modulator/pause?minutes=30');
    b.disabled = false;
    showErr(a.ok ? null : `${paused ? 'resume' : 'pause'}: ${a.error}`);
    dev.tag = null;
    await poll();
  });
}
