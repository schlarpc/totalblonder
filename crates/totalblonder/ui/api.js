// The control API as the UI uses it (SPEC §13.5, §13.7; GET /api/openapi.json is the
// reference). Same origin: every path is absolute on this server. Every request gives the
// API's token (SPEC §13.1) when the browser keeps one; an answer 401 says it has none, or one
// the server refuses, to whoever listens (`onRefused`).

const TOKEN_KEY = 'totalblonder.token';
const refusedBy = [];
let held = null; // the token for this page alone, where the browser's storage is off

/** The token this browser keeps (or this page holds), or null. */
export function token() {
  try { return localStorage.getItem(TOKEN_KEY) || held; } catch { return held; }
}

/** Keeps `t` as this browser's token (for this page alone where storage is off). */
export function saveToken(t) {
  held = t;
  try { localStorage.setItem(TOKEN_KEY, t); } catch { /* this page only */ }
}

/** Forgets this browser's token. */
export function forgetToken() {
  held = null;
  try { localStorage.removeItem(TOKEN_KEY); } catch { /* nothing kept */ }
}

/** `f(answer)` is called at each answer 401: the request needed the token. */
export function onRefused(f) { refusedBy.push(f); }

/** An answer: the status, the body (parsed JSON, or text), the headers. */
export class Answer {
  constructor(status, body, headers) {
    this.status = status;
    this.body = body;
    this.headers = headers;
  }
  get ok() { return this.status >= 200 && this.status < 300; }
  /** The API's error as a person reads it: its message, or the body's text. */
  get error() {
    // (the API's own words for a 401 name its header and the host file's key: the page
    // shows its sign-in instead, and says no more than this)
    if (this.status === 401) return 'not signed in';
    const e = this.body && this.body.error;
    if (e && e.message) return e.message;
    if (typeof this.body === 'string' && this.body.trim()) return this.body.trim();
    return `HTTP ${this.status}`;
  }
}

/** Sends a request; never throws for an HTTP status (a network failure is status 0). */
export async function call(method, path, { body, type, headers = {}, signal } = {}) {
  const h = { ...headers };
  const t = token();
  if (t && !('Authorization' in h)) h.Authorization = `Bearer ${t}`;
  let data;
  if (body !== undefined) {
    h['Content-Type'] = type || 'application/json';
    data = typeof body === 'string' ? body : JSON.stringify(body);
  }
  let res;
  try {
    res = await fetch(path, { method, headers: h, body: data, cache: 'no-store', signal });
  } catch (e) {
    return new Answer(0, 'no answer from the server', new Headers());
  }
  const text = await res.text();
  let parsed = text;
  if ((res.headers.get('Content-Type') || '').startsWith('application/json') && text) {
    try { parsed = JSON.parse(text); } catch { /* left as text */ }
  }
  const a = new Answer(res.status, parsed, res.headers);
  if (a.status === 401) for (const f of refusedBy) f(a);
  return a;
}

/** A GET kept current with If-None-Match: `get()` answers the last body (304 keeps it). */
export class Polled {
  constructor(path) {
    this.path = path;
    this.tag = null;
    this.body = null;
    this.at = 0;          // when the last answer came (ms, performance.now)
    this.inFlight = false;
  }
  async poll() {
    if (this.inFlight) return null;
    this.inFlight = true;
    try {
      const a = await call('GET', this.path, { headers: this.tag ? { 'If-None-Match': this.tag } : {} });
      if (a.status === 304) { this.at = performance.now(); return a; }
      if (a.ok) {
        this.tag = a.headers.get('ETag');
        this.body = a.body;
        this.at = performance.now();
      }
      return a;
    } finally {
      this.inFlight = false;
    }
  }
}

/** A JSON Pointer segment (RFC 6901). */
export const seg = (s) => String(s).replace(/~/g, '~0').replace(/\//g, '~1');

/** The lineup's ETag as an If-Match value: the header's, or the body's bare tag quoted. */
export const quoted = (t) => (t && !t.startsWith('"') && !t.startsWith('W/') ? `"${t}"` : t);
