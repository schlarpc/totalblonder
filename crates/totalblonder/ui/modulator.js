// The modulator (SPEC §13.7.1, GET /api/modulator): its 16 slots desired against observed,
// the drift, the mode (a line-up change: modulator_plan.mode, staged with the edits), pause and
// resume (POST /api/modulator/pause, /resume: at once).

import { call, Polled } from './api.js';
import { esc, mbps, duration } from './fmt.js';
import { stageMode, stagedMode } from './lineup.js';

const $ = (id) => document.getElementById(id);
const dev = new Polled('/api/modulator');
let lastDrift = ''; // (compared as made: a <details> opened by a person stays open)

export async function poll() {
  const a = await dev.poll();
  if (!a) return;
  if (a.status === 404) {
    $('dev-on').hidden = true;
    $('dev-off').hidden = false;
    $('dev-off').textContent = 'The modulator is not supervised by this server.';
    return;
  }
  if (!a.ok && a.status !== 304) { showErr(a.error); return; }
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
const STATE = { in_sync: '', drift: 'drift: being corrected', held: 'drift: write held back', not_read: 'not read yet' };

function draw(d) {
  if (!d) return;
  const sup = $('dev-sup');
  sup.textContent = !d.reachable ? 'unreachable' : d.paused ? `paused ${duration(d.paused_left_s)}` : d.mode;
  sup.className = `v ${!d.reachable ? 'is-bad' : d.paused ? 'is-warn' : ''}`;
  $('dev-drift-ro').hidden = d.drift.length === 0;
  $('dev-drift').textContent = `${d.drift.length} item${d.drift.length === 1 ? '' : 's'}`;
  // (the last read's age only when it is late: the status page is read every 30 s)
  const late = d.read_age_s == null || d.read_age_s > 120;
  $('dev-age-ro').hidden = !late || d.paused;
  $('dev-age').textContent = d.read_age_s == null ? 'never' : `${duration(d.read_age_s)} ago`;
  const staged = stagedMode();
  for (const m of ['report', 'apply']) {
    const b = $(`mode-${m}`);
    const on = (staged ?? d.mode) === m;
    b.setAttribute('aria-pressed', String(on));
    b.classList.toggle('is-on', on);
    b.title = staged && staged === m ? 'Staged: check and apply it under Changes' : '';
  }
  const pb = $('btn-pause');
  pb.textContent = d.paused ? 'Resume' : 'Pause 30 min';
  pb.classList.toggle('is-on', d.paused);
  const held = [];
  if (d.halted) held.push(`Writes stopped: ${d.halted}`);
  if (d.drift.length && d.held_back.stream_table) held.push(`Stream table not written: ${d.held_back.stream_table}`);
  if (d.drift.length && d.held_back.rf_plan) held.push(`RF plan not written: ${d.held_back.rf_plan}`);
  $('dev-held').hidden = held.length === 0;
  $('dev-held').textContent = held.join(' · ');
  const rows = d.rf_modules.map((m) => {
    const slots = d.slots.filter((s) => Math.ceil(s.slot / 4) === m.module);
    const lock = m.locked === false ? ' <span class="tag bad">not locked</span>' : '';
    return `<tbody><tr class="mod"><th colspan="6" scope="rowgroup">RF module ${m.module}${lock}</th></tr>${slots.map((s) => {
      const say = (x) => `${x.name || x.url ? `${x.name} ${url(x.url)}`.trim() : 'empty'}${x.on ? '' : ' (carrier off)'}`;
      const des = s.desired ? say(s.desired) : '—';
      const obs = s.observed ? say(s.observed) : '';
      const input = !s.observed ? '' : s.observed.input === 'present' ? `${mbps(s.observed.bitrate_bps)} Mbit/s` : s.observed.input === 'absent' ? 'absent' : '';
      const why = s.drift.map((x) => `${x.what}: the box has ${x.observed || 'nothing'}, the plan says ${x.expected || 'nothing'}`).join('\n');
      return `<tr class="st-${s.state}"><td class="n">${s.slot}</td><td class="n">${s.rf_channel}</td><td>${esc(des)}</td><td class="${s.drift.length ? 'is-diff' : ''}" title="${esc(why)}">${esc(obs)}</td><td class="n">${esc(input)}</td><td class="state">${esc(STATE[s.state] ?? s.state)}</td></tr>`;
    }).join('')}</tbody>`;
  }).join('');
  const html = `<thead><tr><th scope="col">Slot</th><th scope="col">RF</th><th scope="col">Plan</th><th scope="col">Box</th><th scope="col">Input</th><th scope="col"><span class="vh">State</span></th></tr></thead>${rows}`;
  if ($('slots').innerHTML !== html) $('slots').innerHTML = html;
  // (the drift not of one slot: the RF modules' settings)
  const other = d.drift.filter((x) => !/^slot \d+ /.test(x.what));
  const items = other.map((x) => `<li>${esc(x.what)}: the box has ${esc(x.observed || 'nothing')}, the plan says ${esc(x.expected || 'nothing')}</li>`).join('');
  const folded = !other.length ? '' : `<details><summary>${other.length} RF setting${other.length === 1 ? '' : 's'} differ</summary><ul class="drift-list">${items}</ul></details>`;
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
    showErr(a.ok ? null : `${paused ? 'Resume' : 'Pause'}: ${a.error}`);
    dev.tag = null;
    await poll();
  });
}
