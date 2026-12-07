// Formatting.

export const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
export const mbps = (bps, d = 2) => (bps == null ? '—' : (bps / 1e6).toFixed(d));
export const pct = (x, d = 0) => (x == null ? '—' : `${(x * 100).toFixed(d)} %`);
export const clock = (ms) => {
  const t = new Date(ms);
  const p = (n) => String(n).padStart(2, '0');
  return `${p(t.getHours())}:${p(t.getMinutes())}:${p(t.getSeconds())}`;
};
export const duration = (s) => {
  if (s == null) return '—';
  if (s < 120) return `${s} s`;
  if (s < 7200) return `${Math.round(s / 60)} min`;
  if (s < 172800) return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
  return `${Math.floor(s / 86400)} d ${Math.floor((s % 86400) / 3600)} h`;
};
/**
 * A program's captions as sent now (the live document's `captions`, its language, and the
 * setting): the source in a word, or "none" when captions are set and none are sent (a
 * state, not an alarm: the input has none to give), or "off". `short` for a table cell.
 */
export const captionsWord = (p, short) => {
  const lang = p.captions_language ? ` (${p.captions_language})` : '';
  switch (p.captions) {
    case 'input': return `${short ? 'input' : "the input's own"}${lang}`;
    case 'input_subtitles': return `${short ? 'subtitles' : "the input's subtitle track"}${lang}`;
    case 'file': return `${short ? 'file' : 'caption file'}${lang}`;
    default: return p.captions_from === 'off' ? 'off' : short ? 'none' : 'none now';
  }
};
