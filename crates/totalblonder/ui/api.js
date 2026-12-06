// The control API as the UI uses it (SPEC §13.5, §13.7; GET /api/openapi.json is the
// reference). Same origin: every path is absolute on this server.

/** An answer: the status, the body (parsed JSON, or text), the headers. */
export class Answer {
  constructor(status, body, headers) {
    this.status = status;
    this.body = body;
    this.headers = headers;
  }
  get ok() { return this.status >= 200 && this.status < 300; }
  /** The API's error as it states it: `code: message`, or the body's text. */
  get error() {
    const e = this.body && this.body.error;
    if (e && e.code) return `${this.status} ${e.code}: ${e.message}`;
    if (typeof this.body === 'string' && this.body.trim()) return `${this.status}: ${this.body.trim()}`;
    return `${this.status}`;
  }
}

/** Sends a request; never throws for an HTTP status (a network failure is status 0). */
export async function call(method, path, { body, type, headers = {}, signal } = {}) {
  const h = { ...headers };
  let data;
  if (body !== undefined) {
    h['Content-Type'] = type || 'application/json';
    data = typeof body === 'string' ? body : JSON.stringify(body);
  }
  let res;
  try {
    res = await fetch(path, { method, headers: h, body: data, cache: 'no-store', signal });
  } catch (e) {
    return new Answer(0, `the server did not answer (${e.message})`, new Headers());
  }
  const text = await res.text();
  let parsed = text;
  if ((res.headers.get('Content-Type') || '').startsWith('application/json') && text) {
    try { parsed = JSON.parse(text); } catch { /* left as text */ }
  }
  return new Answer(res.status, parsed, res.headers);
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
