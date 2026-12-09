// A program's caption services (GUIDE §4 "Captions": `captions.services`), edited as a whole
// list (SPEC §13.5.2: a list is inherited whole): one to six, each a language and, if set, the
// input's subtitle track by number. Each one's place says what it goes out on.

import { esc } from './fmt.js';
import { q } from './help.js';

/** The most services a program has (CEA-708's standard services 1 to 6). */
export const MOST = 6;
/** What a program has when no level sets its services. */
export const DEFAULT = [{ language: 'eng' }];

/** What service `i` (from 0) goes out on. */
export const channelOf = (i) => (i === 0 ? 'CC1, service 1' : i === 1 ? 'CC3, service 2' : `service ${i + 1}`);

/** A list as the operator reads it: "eng, spa (track 3)". */
export function summary(list) {
  if (!list.length) return 'none';
  return list.map((s) => `${s.language ?? 'eng'}${s.input_track ? ` (track ${s.input_track})` : ''}`).join(', ');
}

/** Where inherited services come from, as the editor says it. */
const fromName = (from) => (from === 'defaults' ? 'the defaults' : from === 'default' ? 'the default' : from);

/** The editor of a list: `cur` its own services as JSON ('' when it sets none), `inherited`
 * what it takes then ({list, from}), with the way back to it. */
export function editor(cur, inherited) {
  if (cur === '') {
    return `<div class="caps"><div class="row"><span class="lbl">Services${q('captions_services')}</span><span class="val"><span class="dim">${esc(summary(inherited.list))} (from ${esc(fromName(inherited.from))})</span>
      <button type="button" class="btn" data-cap-own>Set services here</button></span></div></div>`;
  }
  const list = JSON.parse(cur);
  const head = `<div class="row"><span class="lbl">Services${q('captions_services')}</span><span class="val">Set here
      <button type="button" class="btn" data-cap-inherit>Use the services from ${esc(fromName(inherited.from))}</button></span></div>`;
  const rows = list.map((s, i) => `<div class="row cap-row" data-i="${i}">
      <label for="cap-l-${i}">Service ${i + 1}</label>
      <input id="cap-l-${i}" class="f-lang" data-cap-k="language" maxlength="3" spellcheck="false" aria-label="Service ${i + 1} language" value="${esc(s.language ?? 'eng')}">
      <input id="cap-t-${i}" class="f-num" data-cap-k="input_track" type="number" min="1" max="255" placeholder="track" aria-label="Service ${i + 1} subtitle track" value="${esc(s.input_track ?? '')}">
      <span class="dim">${channelOf(i)}</span>
      ${list.length > 1 ? `<button type="button" class="btn" data-cap-del="${i}" aria-label="Remove service ${i + 1}">Remove</button>` : ''}
    </div>`).join('');
  const more = list.length < MOST ? '<div class="row"><span class="lbl"></span><button type="button" class="btn" data-cap-add>Add service</button></div>' : '';
  return `<div class="caps">${head}${rows}${more}</div>`;
}

/** The list the editor `box` shows (an empty track left out; the language eng where empty). */
export function read(box) {
  return [...box.querySelectorAll('.cap-row')].map((row) => {
    const s = {};
    for (const el of row.querySelectorAll('[data-cap-k]')) {
      const v = el.value.trim();
      if (v === '') continue;
      s[el.dataset.capK] = el.dataset.capK === 'input_track' ? Number(v) : v;
    }
    if (s.language == null) s.language = 'eng';
    return s;
  });
}
