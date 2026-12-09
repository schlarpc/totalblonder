// A program's (or the plant's default) audio tracks, edited as a whole list (SPEC §13.5.2: a
// list is inherited whole): up to three tracks, each a language, a layout and a codec; the
// keys the page does not edit (a rate, a label, passthrough) are kept as they are.

import { esc } from './fmt.js';

const LAYOUTS = [['auto', 'as the input'], ['stereo', 'stereo'], ['mono', 'mono'], ['5.1', '5.1'], ['7.1', '7.1']];
const CODECS = [['ac3', 'AC-3'], ['eac3', 'E-AC-3']];
/** The most tracks a program has (GUIDE §6). */
export const MOST = 3;
/** A new track: English AC-3 in the input's layout. */
export const NEW_TRACK = { language: 'eng', layout: 'auto' };

const opt = (v, cur, label = v) => `<option value="${esc(v)}"${v === cur ? ' selected' : ''}>${esc(label)}</option>`;

/** A list as the operator reads it: "eng stereo, spa 5.1 E-AC-3". */
export function summary(list) {
  if (!list.length) return 'none';
  return list.map((t) => [t.language ?? 'eng', t.layout === 'auto' ? 'as the input' : t.layout ?? 'stereo', t.codec === 'eac3' ? 'E-AC-3' : ''].filter(Boolean).join(' ')).join(', ');
}

/** The editor of a list: `cur` its own tracks as JSON ('' when it sets none), `inherited`
 * what it takes then ({list, from}; null where nothing is inherited, the plant's defaults). */
export function editor(cur, inherited) {
  if (cur === '') {
    if (inherited) {
      const said = inherited.from === 'the input'
        ? 'As the input: a track for each of its audio streams (up to three), in their languages and layouts'
        : inherited.list.length
        ? `${esc(summary(inherited.list))} <span class="dim">(from ${esc(inherited.from)})</span>`
        : `<span class="is-warn">No sound</span> <span class="dim">(set so: no tracks, from ${esc(inherited.from)})</span>`;
      return `<div class="aud"><div class="row"><span class="lbl">Tracks</span><span class="val">${said}
        <button type="button" class="btn" data-audio-own>Set tracks here</button></span></div></div>`;
    }
    return `<div class="aud"><span class="dim">None set: a program without its own has its input's audio streams, each in its language and layout.</span>
      <button type="button" class="btn" data-audio-add>Add track</button></div>`;
  }
  const list = JSON.parse(cur);
  const rows = list.map((t, i) => `<div class="row aud-row" data-i="${i}">
      <label for="aud-l-${i}">Track ${i + 1}</label>
      <input id="aud-l-${i}" class="f-lang" data-aud-k="language" maxlength="3" spellcheck="false" aria-label="Track ${i + 1} language" value="${esc(t.language ?? 'eng')}">
      <select id="aud-y-${i}" data-aud-k="layout" aria-label="Track ${i + 1} layout">${LAYOUTS.map(([l, n]) => opt(l, t.layout ?? 'stereo', n)).join('')}</select>
      <select id="aud-c-${i}" data-aud-k="codec" aria-label="Track ${i + 1} codec">${CODECS.map(([c, n]) => opt(c, t.codec ?? 'ac3', n)).join('')}</select>
      <button type="button" class="btn" data-audio-del="${i}" aria-label="Remove track ${i + 1}">Remove</button>
    </div>`).join('');
  const more = list.length < MOST ? '<button type="button" class="btn" data-audio-add>Add track</button>' : '';
  const back = inherited ? ' <button type="button" class="btn" data-audio-inherit>Use the default</button>' : '';
  return `<div class="aud">${rows}<div class="row"><span class="lbl"></span>${more}${back}</div></div>`;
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
