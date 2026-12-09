// A program's (or the plant's default) audio tracks, edited as a whole list (SPEC §13.5.2: a
// list is inherited whole): up to three tracks, each a language, a layout and a codec; the
// keys the page does not edit (a rate, a label, passthrough) are kept as they are.

import { esc, stateWord } from './fmt.js';
import { q } from './help.js';

const LAYOUTS = [['auto', 'as input'], ['stereo', 'stereo'], ['mono', 'mono'], ['5.1', '5.1'], ['7.1', '7.1']];
const CODECS = [['ac3', 'AC-3'], ['eac3', 'E-AC-3']];
/** The most tracks a program has (GUIDE §6). */
export const MOST = 3;
/** A new track: English AC-3 in the input's layout. */
export const NEW_TRACK = { language: 'eng', layout: 'auto' };

const opt = (v, cur, label = v) => `<option value="${esc(v)}"${v === cur ? ' selected' : ''}>${esc(label)}</option>`;

/** A list as the operator reads it: "eng stereo, spa 5.1 E-AC-3". */
export function summary(list) {
  if (!list.length) return 'none';
  return list.map((t) => [t.language ?? 'eng', t.layout === 'auto' ? 'as input' : t.layout ?? 'stereo', t.codec === 'eac3' ? 'E-AC-3' : ''].filter(Boolean).join(' ')).join(', ');
}

/** Where inherited tracks come from, as the editor says it: `the input`, `carrier 2`, `the
 * defaults`. */
const fromName = (from) => (from === 'defaults' ? 'the defaults' : from);

/** The editor of a list: `cur` its own tracks as JSON ('' when it sets none), `inherited`
 * what it takes then ({list, from}; null where nothing is inherited, the plant's defaults).
 * A program with tracks of its own has the way back to what it inherits (owner's
 * walkthrough, 2026-12-08: after Set tracks there was none). */
export function editor(cur, inherited) {
  if (cur === '') {
    if (inherited) {
      const said = inherited.from === 'the input'
        ? 'As input'
        : inherited.list.length
        ? `${esc(summary(inherited.list))} (from ${esc(fromName(inherited.from))})`
        : stateWord('No sound', 'warn');
      return `<div class="aud"><div class="row"><span class="lbl">Tracks${q('audio')}</span><span class="val"><span class="dim">${said}</span>
        <button type="button" class="btn" data-audio-own>Set tracks here</button></span></div></div>`;
    }
    return `<div class="aud"><span class="dim">As input</span>
      <button type="button" class="btn" data-audio-add>Add track</button></div>`;
  }
  const list = JSON.parse(cur);
  // (set on this program: said so, with the way back to what it takes without them)
  const head = inherited
    ? `<div class="row"><span class="lbl">Tracks${q('audio')}</span><span class="val">Set here
        <button type="button" class="btn" data-audio-inherit>${inherited.from === 'the input' ? 'Use the input’s tracks' : `Use the tracks from ${esc(fromName(inherited.from))}`}</button></span></div>`
    : '';
  const rows = list.map((t, i) => `<div class="row aud-row" data-i="${i}">
      <label for="aud-l-${i}">Track ${i + 1}</label>
      <input id="aud-l-${i}" class="f-lang" data-aud-k="language" maxlength="3" spellcheck="false" aria-label="Track ${i + 1} language" value="${esc(t.language ?? 'eng')}">
      <select id="aud-y-${i}" data-aud-k="layout" aria-label="Track ${i + 1} layout">${LAYOUTS.map(([l, n]) => opt(l, t.layout ?? 'stereo', n)).join('')}</select>
      <select id="aud-c-${i}" data-aud-k="codec" aria-label="Track ${i + 1} codec">${CODECS.map(([c, n]) => opt(c, t.codec ?? 'ac3', n)).join('')}</select>
      <button type="button" class="btn" data-audio-del="${i}" aria-label="Remove track ${i + 1}">Remove</button>
    </div>`).join('');
  const more = list.length < MOST ? '<button type="button" class="btn" data-audio-add>Add track</button>' : '';
  return `<div class="aud">${head}${rows}${more ? `<div class="row"><span class="lbl"></span>${more}</div>` : ''}</div>`;
}

/** The list the editor `box` shows, over `prev` (its keys the editor does not show kept). */
export function read(box, prev) {
  return [...box.querySelectorAll('.aud-row')].map((row) => {
    const i = Number(row.dataset.i);
    const t = { ...(prev[i] ?? {}) };
    for (const el of row.querySelectorAll('[data-aud-k]')) {
      const k = el.dataset.audK;
      const v = el.value.trim();
      // (the loader's defaults are left out: eng, ac3)
      if ((k === 'codec' && v === 'ac3') || v === '') delete t[k];
      else t[k] = v;
    }
    return t;
  });
}
