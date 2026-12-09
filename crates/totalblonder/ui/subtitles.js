// A file input's subtitle files (GUIDE §5 "Files": `subtitles = [ { path, language } ]`),
// edited as a whole list: each file a path, as the input's own path is given, and an
// optional language. They are the input's first text subtitle tracks.

import { esc } from './fmt.js';
import { q } from './help.js';

/** A list as the operator reads it: "show.en.srt (eng), show.es.srt". */
export function summary(list) {
  if (!list.length) return 'none';
  return list.map((s) => `${(s.path ?? '').split('/').pop()}${s.language ? ` (${s.language})` : ''}`).join(', ');
}

/** The editor of a list: `cur` its files as JSON ('' when it has none). */
export function editor(cur) {
  const list = cur === '' ? [] : JSON.parse(cur);
  const rows = list.map((s, i) => `<div class="row sub-row" data-i="${i}">
      <span class="lbl"><label for="sub-p-${i}">Subtitles ${i + 1}</label>${i === 0 ? q('subtitles') : ''}</span>
      <input id="sub-p-${i}" data-sub-k="path" spellcheck="false" placeholder="/path/file.srt" aria-label="Subtitle file ${i + 1} path" value="${esc(s.path ?? '')}">
      <input id="sub-l-${i}" class="f-lang" data-sub-k="language" maxlength="3" spellcheck="false" placeholder="lang" aria-label="Subtitle file ${i + 1} language" value="${esc(s.language ?? '')}">
      <button type="button" class="btn" data-sub-del="${i}" aria-label="Remove subtitle file ${i + 1}">Remove</button>
    </div>`).join('');
  return `<div class="subs">${rows}<div class="row"><span class="lbl">${list.length ? '' : `Subtitles${q('subtitles')}`}</span><button type="button" class="btn" data-sub-add>Add subtitle file</button></div></div>`;
}

/** The list the editor `box` shows (an empty language left out). */
export function read(box) {
  return [...box.querySelectorAll('.sub-row')].map((row) => {
    const s = { path: '' };
    for (const el of row.querySelectorAll('[data-sub-k]')) {
      const v = el.value.trim();
      if (v !== '' || el.dataset.subK === 'path') s[el.dataset.subK] = v;
    }
    return s;
  });
}
