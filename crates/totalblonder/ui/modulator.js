// The modulator (SPEC §13.7.1, GET /api/modulator): its 16 slots desired against observed,
// the drift, the mode (a line-up change: modulator_plan.mode, staged with the edits), pause and
// resume (POST /api/modulator/pause, /resume: at once), and halted writes: why, what the write
// meant against what the box read back, and their resume (POST /api/modulator/writes/resume).

import { call, Polled } from './api.js';
import { esc, mbps, duration, clock, stateWord } from './fmt.js';
import { stageMode, stagedMode, stagePlan, stagedPlan, S, load, carriers } from './lineup.js';

const $ = (id) => document.getElementById(id);
const dev = new Polled('/api/modulator');
let lastDrift = ''; // (compared as made: a <details> opened by a person stays open)
const FORM = { statusedit: 'stream table', qamconfig: 'RF plan' };

let supervised = null; // false: this server does not supervise one (404)

/** The modulator in a few words, for the Status page: `{text, cls}`. */
export function summary() {
  if (supervised === false) return { text: 'not supervised', cls: 'dim' };
  return dev.body ? said(dev.body) : { text: '—', cls: '' };
}

function said(d) {
  const text = !d.reachable ? 'unreachable' : d.paused ? `paused ${duration(d.paused_left_s)}` : d.halted ? `${d.mode}, writes halted`
    : d.drift.length ? `${d.mode}, ${d.drift.length} drift` : `${d.mode}, in sync`;
  const cls = !d.reachable || d.halted ? 'is-bad' : d.paused || d.drift.length ? 'is-warn' : '';
  return { text, cls };
}

/** The plan box: the lineup's `[modulator_plan]` (or the staged one), its level and each
 * module's first RF channel, staged as they change. A new install has none: the box is not
 * supervised until it is made here (`GET /api/config`'s `modulator_waiting`). */
let planDrawn = null;

function drawPlan() {
  const box = $('dev-plan');
  const waiting = S.config?.modulator_waiting;
  const lp = S.lineup?.modulator_plan;
  // (shown where the server supervises a box, or waits for a plan to)
  box.hidden = !S.lineup || (supervised === false && !waiting);
  if (box.hidden) return;
  const p = stagedPlan() ?? (lp?.level_dbmv != null
    ? {
      level_dbmv: lp.level_dbmv,
      rf: (lp.rf_module ?? []).map((m) => m.first_rf_channel),
      mods: (lp.rf_module ?? []).map((m) => ({ modulation: m.modulation ?? '256b', channel_plan: m.channel_plan ?? 'std' })),
      mode: lp.mode,
    }
    : null);
  // (the fields are set when the plan behind them changes, not at every poll: a plan being
  // typed is not one yet, and would be emptied)
  const sig = JSON.stringify(p);
  if (sig !== planDrawn) {
    planDrawn = sig;
    const set = (id, v) => {
      const el = $(id);
      if (document.activeElement !== el) el.value = v == null ? '' : String(v);
    };
    set('plan-level', p?.level_dbmv);
    for (let i = 1; i <= 4; i++) {
      set(`plan-rf-${i}`, p?.rf?.[i - 1]);
      set(`plan-qam-${i}`, p?.mods?.[i - 1]?.modulation ?? '256b');
      set(`plan-map-${i}`, p?.mods?.[i - 1]?.channel_plan ?? 'std');
    }
    if (lp?.level_dbmv == null) set('plan-mode', p?.mode ?? 'apply');
  }
  $('plan-mode-row').hidden = lp?.level_dbmv != null;
  $('plan-note').hidden = lp?.level_dbmv != null;
  $('plan-note').textContent = 'No plan yet. Set one here, then review and apply it on the Line-up page.';
  $('plan-staged').hidden = !stagedPlan();
}

/** Stages what the plan box says, once every field has a value. */
function readPlan(redrawPending) {
  const n = (id) => ($(id).value === '' ? null : Number($(id).value));
  const level = n('plan-level');
  const rf = [1, 2, 3, 4].map((i) => n(`plan-rf-${i}`));
  if (level == null || rf.some((c) => c == null)) return;
  const mods = [1, 2, 3, 4].map((i) => ({ modulation: $(`plan-qam-${i}`).value, channel_plan: $(`plan-map-${i}`).value }));
  stagePlan({ level_dbmv: level, rf, mods, mode: $('plan-mode').value });
  redrawPending();
  drawPlan();
}

/** The lineup and the plan's configuration, read once for the plan box (opened here first,
 * before any of the Line-up pages read them). */
let reading = null;

export async function poll() {
  if (!S.lineup && !reading) reading = load().finally(() => { reading = null; });
  if (reading) await reading;
  const a = await dev.poll();
  if (!a) return;
  if (a.status === 404) {
    supervised = false;
    $('dev-on').hidden = true;
    $('dev-off').hidden = false;
    $('dev-off').textContent = S.config?.modulator_waiting
      ? 'Not supervised: no plan yet.'
      : 'Not supervised.';
    drawPlan();
    return;
  }
  supervised = true;
  if (!a.ok && a.status !== 304) { showErr(a.error); return; }
  $('dev-on').hidden = false;
  $('dev-off').hidden = true;
  if (a.status !== 304) showErr(null);
  draw(dev.body);
  drawPlan();
}

function showErr(t) {
  $('dev-err').hidden = !t;
  $('dev-err').textContent = t ?? '';
}

const url = (u) => (u ? u.replace(/^udp:\/\//i, '') : 'empty');
const STATE = { in_sync: '', drift: 'drift', held: 'drift, not written', not_read: 'not read' };

function draw(d) {
  if (!d) return;
  const sup = $('dev-sup');
  const supHtml = stateWord(!d.reachable ? 'unreachable' : d.paused ? `paused ${duration(d.paused_left_s)}` : d.halted ? `${d.mode}, writes halted` : d.mode,
    !d.reachable || d.halted ? 'bad' : d.paused ? 'warn' : '');
  if (sup.innerHTML !== supHtml) sup.innerHTML = supHtml;
  drawHalt(d.halted, d.resume_asked);
  $('dev-drift-ro').hidden = d.drift.length === 0;
  $('dev-drift').innerHTML = stateWord(`${d.drift.length} item${d.drift.length === 1 ? '' : 's'}`, 'warn');
  // (the last read's age only when it is late: the status page is read every 30 s)
  const late = d.read_age_s == null || d.read_age_s > 120;
  $('dev-age-ro').hidden = !late || d.paused;
  $('dev-age').innerHTML = stateWord(d.read_age_s == null ? 'never' : `${duration(d.read_age_s)} ago`, 'bad');
  const staged = stagedMode();
  for (const m of ['report', 'apply']) {
    const b = $(`mode-${m}`);
    const on = (staged ?? d.mode) === m;
    b.setAttribute('aria-pressed', String(on));
    b.classList.toggle('is-on', on);
    b.title = staged && staged === m ? 'Staged. Review and apply it on the Line-up page.' : '';
  }
  const pb = $('btn-pause');
  pb.textContent = d.paused ? 'Resume' : 'Pause for Box Admin (30 min)';
  pb.classList.toggle('is-on', d.paused);
  // (a halt says itself above)
  const held = d.drift.length && d.held_back && !d.halted ? `Drift not written: ${d.held_back}` : '';
  $('dev-held').hidden = !held;
  $('dev-held').textContent = held;
  // (each RF module's four slots one group: the module named once, in a cell beside its slots,
  // not in a row between them)
  const rows = d.rf_modules.map((m) => {
    const slots = d.slots.filter((s) => Math.ceil(s.slot / 4) === m.module);
    const lock = m.locked === false ? `<span class="tag">${stateWord('not locked', 'bad')}</span>` : '';
    const mod = `<th class="mod" rowspan="${slots.length}" scope="rowgroup">${m.module}${lock}</th>`;
    return `<tbody>${slots.map((s, i) => {
      const say = (x) => `${x.name || x.url ? `${x.name} ${url(x.url)}`.trim() : 'empty'}${x.on ? '' : ' (carrier off)'}`;
      const des = say(s.desired);
      const obs = s.observed ? say(s.observed) : '';
      const input = !s.observed ? '' : s.observed.input === 'present' ? mbps(s.observed.bitrate_bps) : s.observed.input === 'absent' ? 'absent' : '';
      const why = s.drift.map((x) => `${x.what}: modulator has ${x.observed || 'nothing'}, plan has ${x.expected || 'nothing'}`).join('\n');
      // (a slot is a carrier: carrier N is slot N. An empty one, with no carrier N in the
      // line-up or pending, links to adding it; owner, 2026-12-08: "how do i make new slots
      // on the modulator?")
      const free = !s.desired.name && !s.desired.url && !carriers().some((k) => k.id === String(s.slot));
      const plan = free
        ? `${esc(des)} <a class="btn" href="#carriers?add=${s.slot}" aria-label="Add carrier ${s.slot}">Add Carrier ${s.slot}</a>`
        : esc(des);
      return `<tr class="st-${s.state}">${i === 0 ? mod : ''}<td class="n">${s.slot}</td><td class="n">${s.rf_channel}</td><td>${plan}</td><td class="${s.drift.length ? 'is-diff' : ''}" title="${esc(why)}">${esc(obs)}</td><td class="n">${esc(input)}</td><td class="state">${esc(STATE[s.state] ?? s.state)}</td></tr>`;
    }).join('')}</tbody>`;
  }).join('');
  const html = `<colgroup><col class="c-mod"><col class="c-slot"><col class="c-rf"><col><col><col class="c-in"><col class="c-st"></colgroup><thead><tr><th scope="col">RF module</th><th scope="col" class="n">Slot</th><th scope="col" class="n">RF</th><th scope="col">Plan</th><th scope="col">Box</th><th scope="col" class="n">Input Mb/s</th><th scope="col"><span class="vh">State</span></th></tr></thead>${rows}`;
  if ($('slots').innerHTML !== html) $('slots').innerHTML = html;
  // (the drift not of one slot: the RF modules' settings)
  const other = d.drift.filter((x) => !/^slot \d+ /.test(x.what));
  const items = other.map((x) => `<li>${esc(x.what)}: modulator has ${esc(x.observed || 'nothing')}, plan has ${esc(x.expected || 'nothing')}</li>`).join('');
  const folded = !other.length ? '' : `<details><summary>${stateWord(`${other.length} RF setting${other.length === 1 ? '' : 's'} differ`, 'warn')}</summary><ul class="drift-list">${items}</ul></details>`;
  if (lastDrift !== folded) { lastDrift = folded; $('drift').innerHTML = folded; }
}

const nothing = (v) => v || 'nothing';

// Halted writes: what the write was and why it stopped, each value the box did not take (the
// plan's against what it read back), and the resume.
function drawHalt(h, asked) {
  $('dev-halt').hidden = !h;
  if (!h) return;
  const form = FORM[h.form] ?? h.form;
  const why = h.reason === 'same_drift_returned'
    ? `the ${form} changes back after every write`
    : h.outcome === 'aborted'
      ? `the ${form} write was not sent: ${h.error ?? ''}`
      : h.mismatches.length
        ? `the modulator did not accept the ${form} write`
        : `the ${form} write failed: ${h.error ?? ''}`;
  $('dev-halt-why').textContent = `Halted at ${clock(h.since_unix * 1000)}: ${why}.`;
  const rows = h.mismatches.map((m) => `<tr><td>${esc(m.what)}</td><td>${esc(nothing(m.expected))}</td><td class="is-diff">${esc(nothing(m.observed))}</td></tr>`).join('');
  const html = !rows ? '' : `<thead><tr><th scope="col">Setting</th><th scope="col">Plan</th><th scope="col">${h.reason === 'same_drift_returned' ? 'Box' : 'Box read back'}</th></tr></thead><tbody>${rows}</tbody>`;
  if ($('dev-halt-t').innerHTML !== html) $('dev-halt-t').innerHTML = html;
  $('dev-halt-t').hidden = !rows;
  $('btn-resume-writes').disabled = !!asked;
}

export function bind(redrawPending) {
  const ids = ['plan-level', 'plan-mode'];
  for (let i = 1; i <= 4; i++) ids.push(`plan-rf-${i}`, `plan-qam-${i}`, `plan-map-${i}`);
  for (const id of ids) {
    $(id).addEventListener('change', () => readPlan(redrawPending));
  }
  $('btn-resume-writes').addEventListener('click', async () => {
    const b = $('btn-resume-writes');
    b.disabled = true;
    const a = await call('POST', '/api/modulator/writes/resume');
    showErr(a.ok ? null : `Resume writes: ${a.error}`);
    dev.tag = null;
    await poll();
    b.disabled = !!dev.body?.resume_asked;
  });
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
