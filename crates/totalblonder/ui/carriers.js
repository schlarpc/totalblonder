// The carriers page (SPEC §13.8; the lineup's `carrier[]`, each by its id, the modulator's input
// slot, SPEC §13.5.2; GUIDE §4): every carrier in a table (its destination, interface, TSID and
// programs), one carrier's form (#carriers/<id>: also what its programs inherit), a carrier
// added on a free slot, a carrier removed once no program is on it. The changes are the
// line-up's pending changes (lineup.js): one Check, one Apply, one reload.

import { esc } from './fmt.js';
import * as L from './lineup.js';

// (not taken from lineup.js: the two modules import each other, and this runs first)
const $ = (id) => document.getElementById(id);

const liveCarrier = (id) => L.S.live?.carriers.find((c) => String(c.id) === id);
/** The host's interfaces that carrier `id` may leave on: the modulator takes slot N only on
 * its own port (GIGE1 slots 1-8, GIGE2 9-16; GUIDE §9.1), so an interface of the other port
 * is not offered. */
const interfaces = (id) => {
  const port = Number(id) <= 8 ? 1 : 2;
  return (L.S.config?.output?.interfaces ?? []).filter((i) => i.modulator_port == null || i.modulator_port === port);
};

/** The interface select: Default, then the interfaces carrier `id` may take (and the value
 * set, if it is none of them). */
function interfaceOptions(id, cur) {
  const list = interfaces(id).map((i) => [i.address, i.modulator_port ? `${i.address} (GIGE${i.modulator_port})` : i.address]);
  if (cur && !list.some(([a]) => a === cur)) list.push([cur, cur]);
  return L.opt('', cur, 'Default') + list.map(([a, n]) => L.opt(a, cur, n)).join('');
}

const programsHtml = (id) => L.programsOn(id).map(({ p }) => `<a href="#lineup/${encodeURIComponent(p.id)}">${esc(L.programLabel(p.id))}</a>`).join(', ');

export function drawTable() {
  const host = $('carriers-table');
  if (!L.S.lineup) { host.innerHTML = '<p class="quiet">Reading the line-up…</p>'; return; }
  const pend = L.pending();
  const changed = (id, f) => pend.some((x) => x.what === 'carrier' && x.id === id && (x.field === f || x.field === '@added'));
  const rows = L.carriers().map((k) => {
    const id = k.id;
    const fid = (f) => `ca-${f}-${id}`;
    const v = (f) => L.caValue(k, f);
    const held = L.programsOn(id).length;
    const dirty = pend.some((x) => x.what === 'carrier' && x.id === id && !x.field.startsWith('@'));
    const lc = liveCarrier(id);
    let act;
    if (k.removed) act = `<button type="button" class="btn" data-restore="${esc(id)}" aria-label="Keep carrier ${esc(id)}">Keep</button>`;
    else {
      act = `<a href="#carriers/${id}">Edit</a>`
        + ` <button type="button" class="btn" data-remove="${esc(id)}" aria-label="Remove carrier ${esc(id)}"${held ? ' disabled title="Programs are on it: move them first"' : ''}>Remove</button>`
        + (dirty ? ` <button type="button" class="btn" data-revert="${esc(id)}" aria-label="Revert carrier ${esc(id)}">Revert</button>` : '');
    }
    const gone = k.removed;
    return `<tr data-what="carrier" data-id="${esc(id)}"${gone ? ' class="is-removed"' : ''}>
      ${L.cell(k.isNew || gone, esc(id))}
      <td class="n">${esc(lc?.rf_channel ?? '')}</td>
      ${L.cell(gone || changed(id, 'destination'), gone ? esc(L.caOwn(k, 'destination')) : `<input id="${fid('dst')}" class="f-dst" aria-label="Carrier ${esc(id)} destination" data-f="destination" spellcheck="false" placeholder="udp://address:port" value="${esc(v('destination'))}">`)}
      ${L.cell(gone || changed(id, 'interface_address'), gone ? esc(L.caOwn(k, 'interface_address')) : `<select id="${fid('if')}" aria-label="Carrier ${esc(id)} interface" data-f="interface_address">${interfaceOptions(id, v('interface_address'))}</select>`)}
      ${L.cell(gone || changed(id, 'tsid'), gone ? esc(L.caOwn(k, 'tsid')) : `<input id="${fid('ts')}" class="f-num" aria-label="Carrier ${esc(id)} TSID" data-f="tsid" type="number" min="0" max="65535" step="1" placeholder="${esc(L.tsidName(L.carrierDefault(id, 'tsid')))}" value="${esc(v('tsid'))}">`)}
      ${L.cell(gone, held ? programsHtml(id) : '<span class="dim">none</span>', 'c-used')}
      <td class="c-act">${act}</td>
    </tr>`;
  }).join('');
  L.keepFocus(host, () => {
    host.innerHTML = `<table class="t carriers"><thead><tr>
      <th scope="col">Carrier</th><th scope="col" class="n">RF</th><th scope="col">Destination</th><th scope="col">Interface</th><th scope="col">TSID</th><th scope="col">Programs</th><th scope="col"><span class="vh">Actions</span></th>
      </tr></thead><tbody>${rows || '<tr><td colspan="7">No carriers.</td></tr>'}</tbody></table>`;
  });
  drawAdd();
}

/** The add row's free slots. */
function drawAdd() {
  const sel = $('ac-id');
  const taken = new Set(L.carriers().map((k) => k.id));
  const free = [];
  for (let i = 1; i <= 16; i++) if (!taken.has(String(i))) free.push(String(i));
  const cur = free.includes(sel.value) ? sel.value : free[0];
  const html = free.map((i) => L.opt(i, cur)).join('');
  if (sel.innerHTML !== html) sel.innerHTML = html;
  $('ac-add').disabled = free.length === 0;
  suggestDestination();
}

/** One carrier's settings: its slot and TSID, where it goes, what its programs inherit. */
export function drawForm(k) {
  const host = $('lineup-form');
  const id = k.id;
  const pend = L.pending();
  const ch = (f) => pend.find((x) => x.what === 'carrier' && x.id === id && x.field === f);
  const v = (f) => L.shown(f, L.caValue(k, f));
  const def = (f) => L.shown(f, L.carrierDefault(id, f));
  const row = (f, label, control, unit) => L.formRow(ch(f), f, label, control, unit);
  const lc = liveCarrier(id);
  const progs = programsHtml(id);
  const dflt = (f) => (f === 'standby_input' ? `Default (${L.standbyName(def(f))})` : def(f) ? `Default (${def(f)})` : 'Default');
  $('lineup-crumb').innerHTML = `<a href="#carriers">Carriers</a> › Carrier ${esc(id)}`;
  host.dataset.what = 'carrier';
  host.dataset.id = id;
  L.keepFocus(host, () => {
    host.innerHTML = `<div class="form">
      <div class="fields">
        <div class="sec"><h3>Identity</h3><div class="rows">
          <div class="row${k.isNew || k.removed ? ' is-changed' : ''}"><span class="lbl">Carrier</span><span>${esc(id)}</span>${k.isNew ? '<span class="was">new</span>' : k.removed ? '<span class="was">removed</span>' : ''}</div>
          ${lc?.rf_channel != null ? `<div class="row"><span class="lbl">RF channel</span><span>${esc(lc.rf_channel)}</span></div>` : ''}
          ${row('tsid', 'TSID', `<input id="pf-tsid" data-f="tsid" type="number" min="0" max="65535" step="1" placeholder="${esc(L.tsidName(def('tsid')))}" value="${esc(v('tsid'))}">`)}
        </div></div>
        <div class="sec"><h3>Output</h3><div class="rows">
          ${row('destination', 'Destination', `<input id="pf-destination" data-f="destination" spellcheck="false" placeholder="udp://address:port" value="${esc(v('destination'))}">`)}
          ${row('interface_address', 'Interface', `<select id="pf-interface_address" data-f="interface_address">${interfaceOptions(id, v('interface_address'))}</select>`)}
        </div></div>
        <div class="sec"><h3>Programs</h3><div class="rows">
          ${row('format', 'Format', `<select id="pf-format" data-f="format">${L.opt('', v('format'), dflt('format'))}${L.FORMATS.map((f) => L.opt(f, v('format'))).join('')}</select>`)}
          ${row('max_kbps', 'Max rate', `<input id="pf-max_kbps" data-f="max_kbps" type="number" step="0.5" min="1" max="40" placeholder="${esc(def('max_kbps'))}" value="${esc(v('max_kbps'))}">`, 'Mb/s')}
          ${row('standby_input', 'Standby input', `<select id="pf-standby_input" data-f="standby_input">${L.inputOptions(v('standby_input'), dflt('standby_input'))}</select>`)}
          <div class="row"><span class="lbl">On it</span><span class="val">${progs || '<span class="dim">No programs.</span>'}</span></div>
        </div></div>
      </div>
      <aside class="help" aria-label="Help">
        <h4>Carrier</h4><p>The modulator's input slot, 1 to 16. It does not change.</p>
        <h4>Destination</h4><p>Where its multiplex goes: <code>udp://ADDRESS:PORT</code>, <code>rtp://ADDRESS:PORT</code>, or <code>file:/PATH</code>. For the modulator, a multicast group of its own, as <code>udp://239.10.0.1:5000</code>: the supervisor writes it into the slot.</p>
        <h4>Interface</h4><p>Which of the host's output addresses it leaves from. The host's configuration lists them.</p>
        <h4>Programs</h4><p>Format, max rate and standby input are what its programs take when they do not set their own.</p>
        <h4>Remove</h4><p>Only once no program is on it: move them on the <a href="#lineup">Line-up</a> page first.</p>
      </aside>
    </div>`;
  });
}

/** A new carrier's destination, suggested: a multicast group of its own for its slot (GUIDE
 * §9.1), kept until a person types another. */
export function suggestDestination() {
  const id = $('ac-id').value;
  const d = $('ac-dst');
  if (d.value && d.value !== d.dataset.suggested) return;
  d.value = id ? `udp://239.10.0.${id}:5000` : '';
  d.dataset.suggested = d.value;
}

export function bind() {
  $('ac-id').addEventListener('change', suggestDestination);
  $('ac-form').addEventListener('submit', (e) => {
    e.preventDefault();
    const id = $('ac-id').value;
    const err = L.addCarrier(id, $('ac-dst').value);
    $('ac-err').hidden = !err;
    $('ac-err').textContent = err ?? '';
    if (err) return;
    $('ac-dst').value = '';
    $('ac-dst').dataset.suggested = '';
    location.hash = `carriers/${id}`;
  });
}
