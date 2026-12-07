//! The server's HTTP listeners (SPEC §13.1, §13.6): hyper's HTTP/1.1 server on a tokio
//! runtime of their own.
//!
//! **What may wait on what** (ARCHITECTURE §1, "The HTTP server is beside the stream"): the
//! threads that keep the stream's time (the muxes, the pacers, the video hub, audio) never
//! wait on this server. A handler reaches the rest of the server only as the hand-rolled
//! server's did: atomics and counters, snapshots made by their owners behind short locks no
//! real-time thread holds across anything, the [`crate::control::Registry`], the reload
//! transaction's bounded channel to the main thread (`try_send`, then the handler waits for
//! the main thread's answer, never the other way), and a viewer's ring, which the mux thread
//! fills without waiting (`tb_output::tap`). A client that does not read, or reads slowly,
//! holds a task of this runtime and nothing else: its ring fills and drops, and its socket
//! is closed after [`WRITE_STALL`]. `tests::a_stalled_server_holds_up_no_mux` pins it: with
//! every thread of this runtime held, a tap is fed as fast as before.
//!
//! **The runtime** ([`runtime`]): [`WORKERS`] worker threads and at most [`BLOCKING`] for the
//! handlers, all named `http`, at the default policy, made the first time a listener is
//! served. Each keeps to the CPUs the threads that keep the stream's time leave
//! ([`crate::crew::keep_beside`]). The handlers are the control API's, unchanged: synchronous,
//! each on a blocking thread of the runtime, so that a reload's handler, which waits for the
//! main thread, holds no worker.
//!
//! **Each listener** ([`serve`]): a [`Site`] (what it answers) on an address, until it is
//! retired ([`Listener::retire`]): it accepts no more connections and closes its socket at
//! once; a connection that is answering a request finishes it (the reload that moved the
//! listener is answered on the connection it came on) and closes; a viewer's stream ends.
//! Per connection:
//!
//! - HTTP/1.1 with keep-alive, at most [`CONNECTIONS`] at once per listener (one more is
//!   answered 503 `busy` by the listener itself and closed); a request head must come
//!   within [`HEAD_WAIT`] (also the wait between two requests);
//! - a head over [`HEAD_LIMIT`] is 431 `too_large` (one over [`BUFFER`], or with more than
//!   [`MAX_HEADERS`] fields, is 431 with no body, from hyper itself); a body over
//!   [`BODY_LIMIT`] is 413 `too_large`, by its `Content-Length` before any of it is read or
//!   as it comes when chunked; after either the connection is closed, and what the client
//!   still sends is read and dropped for a moment ([`LINGER`]), so that it reads the answer
//!   rather than a reset;
//! - a body must come whole within [`BODY_WAIT`]; one that does not is not handled at all:
//!   the connection is closed with no answer;
//! - a write that the client takes nothing of for [`WRITE_STALL`] ends the connection.
//!
//! **Which names it answers to** ([`misdirected`]; SPEC §13.1): every request of every
//! listener, reads included, names in its `Host` a name the server answers to, or is 421
//! `misdirected` and reaches no handler. Without it a page of another site whose name is made
//! to resolve to this address (DNS rebinding) is same-origin to the browser, and could read
//! the state, a stream, or write. Answered to, the port not looked at (a tunnel's own port
//! is another): the address the connection came to and the listener's bound address, as
//! literals; `localhost` and every loopback address when the connection came in on loopback;
//! and the names the site gives ([`Site::hosts`], `[control] hosts`). An HTTP/1.1 request
//! with no `Host`, or with two, is 400 (RFC 9112 §3.2); an HTTP/1.0 request with none is
//! answered (no browser sends one). An absolute-form target's authority stands for the
//! `Host` (RFC 9112 §3.2.2).

use std::convert::Infallible;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::os::fd::{AsFd, OwnedFd};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::{Frame, Incoming, SizeHint};
use hyper::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HeaderName, HeaderValue};
use hyper::{Response, StatusCode};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};

use crate::control::{HttpAnswer, HttpRequest, Payload};

/// The runtime's worker threads: they read requests and write answers, nothing else.
pub const WORKERS: usize = 2;
/// The most threads the handlers run on at once.
pub const BLOCKING: usize = 16;
/// Every thread of the runtime, at most (`check::tasks_needed` counts them).
pub const THREADS: u64 = (WORKERS + BLOCKING) as u64;
/// The most a request's head may be (431 over it).
pub const HEAD_LIMIT: usize = 8 * 1024;
/// The most a request's body may be (413 over it).
pub const BODY_LIMIT: usize = 1024 * 1024;
/// hyper's read buffer: a head that does not fit is hyper's own 431.
pub const BUFFER: usize = 64 * 1024;
/// The most fields of a head (hyper's own 431 over it).
pub const MAX_HEADERS: usize = 128;
/// The longest wait for a request's head, and between two requests of a connection.
pub const HEAD_WAIT: Duration = Duration::from_secs(10);
/// The longest wait for a request's body.
pub const BODY_WAIT: Duration = Duration::from_secs(10);
/// A connection whose client takes nothing for this long is closed.
pub const WRITE_STALL: Duration = Duration::from_secs(10);
/// The most connections of a listener at once.
pub const CONNECTIONS: usize = 512;
/// After a 413 or a 431, how long what the client still sends is read and dropped.
pub const LINGER: Duration = Duration::from_millis(500);

/// What a listener answers: its requests are handed to [`Site::answer`] on a blocking
/// thread.
pub trait Site: Send + Sync + 'static {
    /// What the listener is called in the log.
    fn label(&self) -> &'static str;
    /// The answer to `req`. HEAD is answered as GET here; its body is not sent.
    fn answer(&self, req: &HttpRequest) -> HttpAnswer;
    /// An answer the listener gives itself (431, 413, 503 over [`CONNECTIONS`]), with the
    /// headers the site gives every answer.
    fn dress(&self, a: HttpAnswer) -> HttpAnswer {
        a
    }
    /// The names it answers to besides its own addresses and loopback's ([`misdirected`]),
    /// asked at each request: `[control] hosts` of the plan that runs.
    fn hosts(&self) -> Vec<String> {
        Vec::new()
    }
}

/// The runtime of the HTTP listeners (the module documentation has its threads), made at
/// the first call.
pub fn runtime() -> io::Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    if let Some(r) = RUNTIME.get() {
        return Ok(r);
    }
    let r = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKERS)
        .max_blocking_threads(BLOCKING)
        .thread_name("http")
        .thread_keep_alive(Duration::from_secs(10))
        .on_thread_start(crate::crew::keep_beside)
        .enable_io()
        .enable_time()
        .build()?;
    // (two threads that made one at once: the other's is dropped here, unused)
    Ok(RUNTIME.get_or_init(|| r))
}

/// A listener being served: its address, and what retires it.
#[derive(Debug)]
pub struct Listener {
    addr: SocketAddr,
    retire: watch::Sender<bool>,
}

impl Listener {
    /// The address it listens on.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Retires it (the module documentation has what that does). Dropping a [`Listener`]
    /// does not: it serves on until the process ends.
    pub fn retire(&self) {
        self.retire.send_replace(true);
    }
}

/// Until `rx` says retired (never, once its sender is gone without saying so).
async fn retired(rx: &mut watch::Receiver<bool>) {
    if rx.wait_for(|r| *r).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Serves `site` on `addr` until the listener is retired. The address is bound when this
/// returns; [`Listener::addr`] is the one bound (a port 0 made concrete).
pub fn serve(addr: SocketAddr, site: Arc<dyn Site>) -> io::Result<Listener> {
    let rt = runtime()?;
    let l = std::net::TcpListener::bind(addr)?;
    l.set_nonblocking(true)?;
    let addr = l.local_addr()?;
    let l = {
        let _in = rt.enter();
        tokio::net::TcpListener::from_std(l)?
    };
    let (tx, rx) = watch::channel(false);
    tracing::info!(%addr, "{}", site.label());
    rt.spawn(accept(l, addr, site, rx));
    Ok(Listener { addr, retire: tx })
}

/// The listener's loop: a task per connection.
async fn accept(
    l: tokio::net::TcpListener,
    addr: SocketAddr,
    site: Arc<dyn Site>,
    mut retire: watch::Receiver<bool>,
) {
    let slots = Arc::new(Semaphore::new(CONNECTIONS));
    loop {
        let s = tokio::select! {
            biased;
            () = retired(&mut retire) => break,
            r = l.accept() => match r {
                Ok((s, _)) => s,
                Err(e) => {
                    // (none can be taken now, out of descriptors: not a busy loop)
                    tracing::debug!(%addr, "accept: {e}");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    continue;
                }
            },
        };
        match slots.clone().try_acquire_owned() {
            Ok(slot) => {
                tokio::spawn(connection(s, addr, site.clone(), retire.clone(), slot));
            }
            Err(_) => {
                // (never waits: what the socket does not take is lost)
                let a = site.dress(crate::control::json_error(
                    "503 Service Unavailable",
                    "busy",
                    "too many connections",
                ));
                let _ = s.try_write(&raw_answer(&a));
            }
        }
    }
    drop(l);
    tracing::info!(%addr, "{}: this listener is closed", site.label());
}

/// `a` as the bytes of a whole answer that closes the connection (the listener's own 503).
fn raw_answer(a: &HttpAnswer) -> Vec<u8> {
    let mut head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n",
        a.status,
        a.content_type,
        a.body.len()
    );
    for (n, v) in &a.headers {
        head.push_str(&format!("{n}: {v}\r\n"));
    }
    head.push_str("Connection: close\r\n\r\n");
    let mut out = head.into_bytes();
    out.extend_from_slice(a.body.as_bytes());
    out
}

/// What the requests of one connection share.
struct Conn {
    /// The socket, for its options (a viewer's send buffer).
    sock: Option<OwnedFd>,
    /// After its answer, what the client still sends is read and dropped for a moment.
    linger: AtomicBool,
    /// The listener's retirement.
    retire: watch::Receiver<bool>,
    /// The address the connection came to, and the listener's bound address.
    local: Option<SocketAddr>,
    bind: SocketAddr,
}

/// The connection closes with no answer (a body that did not come, a handler that panicked).
#[derive(Debug)]
struct Closed(&'static str);

impl std::fmt::Display for Closed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Closed {}

type Answering = Pin<Box<dyn Future<Output = Result<Response<Out>, Closed>> + Send>>;

/// One connection, until it closes.
async fn connection(
    s: tokio::net::TcpStream,
    bind: SocketAddr,
    site: Arc<dyn Site>,
    mut retire: watch::Receiver<bool>,
    _slot: OwnedSemaphorePermit,
) {
    let _ = s.set_nodelay(true);
    let conn = Arc::new(Conn {
        sock: s.as_fd().try_clone_to_owned().ok(),
        linger: AtomicBool::new(false),
        retire: retire.clone(),
        local: s.local_addr().ok(),
        bind,
    });
    let svc = {
        let conn = conn.clone();
        hyper::service::service_fn(move |req| -> Answering {
            Box::pin(answer(site.clone(), conn.clone(), req))
        })
    };
    let mut b = hyper::server::conn::http1::Builder::new();
    b.timer(hyper_util::rt::TokioTimer::new())
        .header_read_timeout(HEAD_WAIT)
        .title_case_headers(true)
        .max_buf_size(BUFFER)
        .max_headers(MAX_HEADERS);
    let mut c = b.serve_connection(hyper_util::rt::TokioIo::new(Timed::new(s)), svc);
    let mut closing = false;
    let ended = loop {
        tokio::select! {
            r = std::future::poll_fn(|cx| c.poll_without_shutdown(cx)) => break r,
            () = retired(&mut retire), if !closing => {
                closing = true;
                Pin::new(&mut c).graceful_shutdown();
            }
        }
    };
    if let Err(e) = ended {
        tracing::debug!("http connection: {e}");
        return;
    }
    let mut s = c.into_parts().io.into_inner().s;
    let _ = s.shutdown().await;
    if conn.linger.load(Ordering::Relaxed) {
        // (a request refused before its body was read, 413 or 431: what the client still
        // sends is read and dropped, a little and for a moment, so that closing does not reset
        // the connection before the client has read the answer)
        let mut sink = vec![0u8; 16 << 10];
        let mut left = 4 * BODY_LIMIT;
        let _ = tokio::time::timeout(LINGER, async {
            while left > 0 {
                match s.read(&mut sink).await {
                    Ok(0) | Err(_) => break,
                    Ok(k) => left = left.saturating_sub(k),
                }
            }
        })
        .await;
    }
}

/// The size of a request's head as parsed: its request line, each field's name and value
/// (optional whitespace not counted), and the empty line.
fn head_len(h: &hyper::http::request::Parts) -> usize {
    let target = h.uri.path_and_query().map_or(1, |p| p.as_str().len());
    let fields: usize = h
        .headers
        .iter()
        .map(|(n, v)| n.as_str().len() + 2 + v.len() + 2)
        .sum();
    h.method.as_str().len() + 1 + target + " HTTP/1.1\r\n".len() + fields + 2
}

/// One request: its head and body checked and read, the site's answer made on a blocking
/// thread, and sent.
async fn answer(
    site: Arc<dyn Site>,
    conn: Arc<Conn>,
    req: hyper::Request<Incoming>,
) -> Result<Response<Out>, Closed> {
    let (head, body) = req.into_parts();
    let head_only = head.method == hyper::Method::HEAD;
    let refuse = |status: &'static str, why: &str| {
        conn.linger.store(true, Ordering::Relaxed);
        let a = site.dress(crate::control::json_error(status, "too_large", why));
        let mut r = respond(a, head_only, &conn);
        r.headers_mut()
            .insert(CONNECTION, HeaderValue::from_static("close"));
        Ok(r)
    };
    if head_len(&head) > HEAD_LIMIT {
        return refuse(
            "431 Request Header Fields Too Large",
            "the request's head is over 8 KiB",
        );
    }
    let declared = head
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok());
    if declared.is_some_and(|n| n > BODY_LIMIT as u64) {
        return refuse("413 Content Too Large", "the body is over 1 MiB");
    }
    let limited = http_body_util::Limited::new(body, BODY_LIMIT);
    let body = match tokio::time::timeout(BODY_WAIT, limited.collect()).await {
        Ok(Ok(b)) => b.to_bytes(),
        Ok(Err(e)) if e.is::<http_body_util::LengthLimitError>() => {
            return refuse("413 Content Too Large", "the body is over 1 MiB");
        }
        Ok(Err(_)) => return Err(Closed("the client went before its body was whole")),
        Err(_) => return Err(Closed("the body did not come in time")),
    };
    if let Some((status, code, why)) = misdirected(&head, conn.local, conn.bind, &site.hosts()) {
        let a = site.dress(crate::control::json_error(status, code, &why));
        return Ok(respond(a, head_only, &conn));
    }
    let req = HttpRequest {
        method: head.method.as_str().to_owned(),
        path: head.uri.path().to_owned(),
        query: head.uri.query().unwrap_or("").to_owned(),
        headers: head
            .headers
            .iter()
            .map(|(n, v)| {
                (
                    n.as_str().to_owned(),
                    String::from_utf8_lossy(v.as_bytes()).trim().to_owned(),
                )
            })
            .collect(),
        body: body.to_vec(),
    };
    let s = site.clone();
    match tokio::task::spawn_blocking(move || s.answer(&req)).await {
        Ok(a) => Ok(respond(a, head_only, &conn)),
        Err(e) => {
            tracing::error!("{}: a handler failed: {e}", site.label());
            Err(Closed("the handler failed"))
        }
    }
}

/// Why a request is not answered for the name it gives, if it is not ([`self`] has the rule):
/// the status, the error code and the message. `local` is the address the connection came
/// to, `bind` the listener's, `hosts` the configured names as [`host_name`] gives them.
pub fn misdirected(
    head: &hyper::http::request::Parts,
    local: Option<SocketAddr>,
    bind: SocketAddr,
    hosts: &[String],
) -> Option<(&'static str, &'static str, String)> {
    let bad = |why: String| Some(("400 Bad Request", "bad_request", why));
    let given: Vec<&HeaderValue> = head.headers.get_all(hyper::header::HOST).iter().collect();
    if given.len() > 1 {
        return bad("more than one Host field (RFC 9112 §3.2)".to_owned());
    }
    let authority = match head.uri.authority() {
        Some(a) => a.as_str().to_owned(),
        None => match given.first() {
            Some(v) => match v.to_str() {
                Ok(v) => v.trim().to_owned(),
                Err(_) => return bad("a Host that is not text".to_owned()),
            },
            None if head.version == hyper::Version::HTTP_10 => return None,
            None => return bad("an HTTP/1.1 request must give its Host (RFC 9112 §3.2)".to_owned()),
        },
    };
    let Some(name) = host_of(&authority) else {
        return bad(format!("Host {authority:?} is not a host and port"));
    };
    let canonical = |a: std::net::IpAddr| a.to_canonical();
    let ip = name.parse::<std::net::IpAddr>().ok().map(canonical);
    let local_ip = local.map(|l| canonical(l.ip()));
    let loopback = local_ip.is_some_and(|l| l.is_loopback());
    let ok = ip.is_some_and(|a| Some(a) == local_ip || a == canonical(bind.ip()))
        || loopback && (name == "localhost" || ip.is_some_and(|a| a.is_loopback()))
        || hosts.iter().any(|h| {
            *h == name || ip.is_some() && h.parse::<std::net::IpAddr>().ok().map(canonical) == ip
        });
    (!ok).then(|| {
        (
            "421 Misdirected Request",
            "misdirected",
            format!(
                "Host {authority}: this server answers to the address it was reached at, to \
                 localhost when reached on loopback, and to the names of [control] hosts; a \
                 page whose name was made to resolve to this address (DNS rebinding) is refused"
            ),
        )
    })
}

/// A configured name (`[control] hosts`) as [`misdirected`] compares it: a DNS name or an
/// address (IPv6 with or without brackets), with no port; lower case, no trailing dot, IPv6
/// without brackets. `None`: not one.
pub fn host_name(s: &str) -> Option<String> {
    let s = s.trim();
    if let Ok(a) = s.parse::<std::net::Ipv6Addr>() {
        return Some(a.to_string());
    }
    let h = host_of(s)?;
    let dns = |h: &str| {
        h.split('.')
            .all(|l| !l.is_empty() && l.len() <= 63 && !l.starts_with('-') && !l.ends_with('-'))
            && !h.contains(':')
    };
    // (no port: the port is never compared)
    let bare = !s.contains(':') || s.starts_with('[') && s.ends_with(']');
    (bare && h.len() <= 253 && (h.parse::<std::net::IpAddr>().is_ok() || dns(&h))).then_some(h)
}

/// The host of `authority` (`host[:port]`, an IPv6 address in brackets), lower case, without
/// a trailing dot, an IPv6 address without its brackets; `None` when it is not one.
fn host_of(authority: &str) -> Option<String> {
    let a = authority.trim();
    let (host, port) = match a.strip_prefix('[') {
        Some(rest) => {
            let (h, after) = rest.split_once(']')?;
            h.parse::<std::net::Ipv6Addr>().ok()?;
            (
                h,
                after.strip_prefix(':').or(after.is_empty().then_some(""))?,
            )
        }
        None => match a.rsplit_once(':') {
            Some((h, p)) => (h, p),
            None => (a, ""),
        },
    };
    if !port.bytes().all(|b| b.is_ascii_digit()) || port.len() > 5 {
        return None;
    }
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let fine = |b: u8| b.is_ascii_alphanumeric() || b"-.:".contains(&b);
    (!host.is_empty() && host.bytes().all(fine)).then_some(host)
}

/// The response of `a`: its status line as given, its type, its length (a HEAD's is the
/// GET's), its headers, its body (none for a HEAD).
fn respond(a: HttpAnswer, head_only: bool, conn: &Conn) -> Response<Out> {
    let code = a
        .status
        .get(..3)
        .and_then(|c| c.parse::<u16>().ok())
        .and_then(|c| StatusCode::from_u16(c).ok())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let reason = a.status.get(4..).unwrap_or("");
    let (body, len) = match a.other.map(|o| *o) {
        None => (Out::whole(a.body.into_bytes()), None),
        Some(Payload::Bytes(b)) => (Out::whole(b), None),
        Some(Payload::Stream(w)) => {
            let (tx, rx) = mpsc::channel(1);
            if let Some(fd) = &conn.sock {
                let _ = rustix::net::sockopt::set_socket_send_buffer_size(
                    fd,
                    crate::tuner::SEND_BUFFER,
                );
            }
            tokio::spawn(crate::tuner::pump(w, tx, conn.retire.clone()));
            (Out::Stream(rx), None)
        }
        Some(Payload::StreamHead) => (Out::Full(None), Some(None)),
    };
    // (the length of a whole body is said in the head, a HEAD's too: the GET's)
    let len = len.unwrap_or_else(|| body.len());
    let body = if head_only { Out::Full(None) } else { body };
    let mut r = Response::new(body);
    *r.status_mut() = code;
    if code.canonical_reason() != Some(reason)
        && let Ok(p) = hyper::ext::ReasonPhrase::try_from(reason.as_bytes())
    {
        r.extensions_mut().insert(p);
    }
    let h = r.headers_mut();
    if let Ok(v) = HeaderValue::from_str(a.content_type) {
        h.insert(CONTENT_TYPE, v);
    }
    // (a 304 says no length: it would be the 200's, RFC 9110 §15.4.5)
    if let Some(n) = len.filter(|_| code != StatusCode::NOT_MODIFIED) {
        h.insert(CONTENT_LENGTH, HeaderValue::from(n));
    }
    for (n, v) in a.headers {
        if let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(n.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            h.append(n, v);
        }
    }
    r
}

/// A response's body: whole, or a viewer's stream as it comes (a chunk each).
#[derive(Debug)]
pub enum Out {
    /// Whole (`None`: none, or sent).
    Full(Option<Bytes>),
    /// A stream's chunks, each whole packets, until the sender ends.
    Stream(mpsc::Receiver<Bytes>),
}

impl Out {
    fn whole(b: Vec<u8>) -> Out {
        Out::Full(Some(Bytes::from(b)))
    }

    /// Its length, when it is whole.
    fn len(&self) -> Option<u64> {
        match self {
            Out::Full(b) => Some(b.as_ref().map_or(0, |b| b.len() as u64)),
            Out::Stream(_) => None,
        }
    }
}

impl hyper::body::Body for Out {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match self.get_mut() {
            Out::Full(b) => Poll::Ready(b.take().map(|b| Ok(Frame::data(b)))),
            Out::Stream(rx) => rx.poll_recv(cx).map(|c| c.map(|b| Ok(Frame::data(b)))),
        }
    }

    fn is_end_stream(&self) -> bool {
        matches!(self, Out::Full(None))
    }

    fn size_hint(&self) -> SizeHint {
        match self.len() {
            Some(n) => SizeHint::with_exact(n),
            None => SizeHint::default(),
        }
    }
}

/// A connection's socket whose writes end in an error once the client has taken nothing
/// for [`WRITE_STALL`].
struct Timed {
    s: tokio::net::TcpStream,
    stalled: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Timed {
    fn new(s: tokio::net::TcpStream) -> Self {
        Timed { s, stalled: None }
    }

    /// `r`, a write's outcome; a write that waits arms the stall's timer, one that is taken
    /// clears it.
    fn wrote(
        &mut self,
        cx: &mut Context<'_>,
        r: Poll<io::Result<usize>>,
    ) -> Poll<io::Result<usize>> {
        if r.is_ready() {
            self.stalled = None;
            return r;
        }
        let t = self
            .stalled
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(WRITE_STALL)));
        match t.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the client took nothing for 10 s",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl AsyncRead for Timed {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().s).poll_read(cx, buf)
    }
}

impl AsyncWrite for Timed {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.s).poll_write(cx, buf);
        me.wrote(cx, r)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        let r = Pin::new(&mut me.s).poll_write_vectored(cx, bufs);
        me.wrote(cx, r)
    }

    fn is_write_vectored(&self) -> bool {
        self.s.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().s).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().s).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::sync::atomic::AtomicU64;
    use std::time::Instant;

    /// The status line of `head` (a request line and fields, no empty line) sent to `addr`.
    fn status(addr: SocketAddr, head: &str) -> String {
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        write!(s, "{head}\r\nConnection: close\r\n\r\n").unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        out.lines().next().unwrap_or("").to_owned()
    }

    fn with_host(addr: SocketAddr, req: &str, host: &str) -> String {
        status(addr, &format!("{req} HTTP/1.1\r\nHost: {host}"))
    }

    /// The names a listener answers to (SPEC §13.1, against DNS rebinding), both ways: on a
    /// listener of 127.0.0.1, the address it was reached at and loopback's names, whatever
    /// the port; a configured name, as it is read at each request (a reload changes it in
    /// place); nothing else, for a read as for a write (421 `misdirected`). Without a `Host`,
    /// HTTP/1.1 is 400 and HTTP/1.0 answered; two `Host`s are 400; an absolute-form target's
    /// authority is the one looked at.
    #[test]
    fn a_request_is_answered_only_for_a_name_the_server_has() {
        let names = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let mut r = crate::control::Registry::default();
        let n = names.clone();
        r.set_hosts(Arc::new(move || n.lock().unwrap().clone()));
        let l = serve(([127, 0, 0, 1], 0).into(), Arc::new(r)).unwrap();
        let (addr, port) = (l.addr(), l.addr().port());
        let ok = "HTTP/1.1 200 OK";
        let refused = "HTTP/1.1 421 Misdirected Request";
        for host in [
            format!("127.0.0.1:{port}"),
            "127.0.0.1".to_owned(),
            format!("localhost:{port}"),
            "LocalHost.:8090".to_owned(),
            "[::1]:8090".to_owned(),
            "127.0.0.2".to_owned(),
        ] {
            assert_eq!(with_host(addr, "GET /healthz", &host), ok, "{host}");
        }
        for host in [
            format!("evil.example:{port}"),
            "evil.example".to_owned(),
            "localhost.evil.example".to_owned(),
            "127.0.0.1.evil.example".to_owned(),
            "headend.lan:8090".to_owned(),
            format!("10.0.0.1:{port}"),
        ] {
            assert_eq!(with_host(addr, "GET /healthz", &host), refused, "{host}");
            assert_eq!(with_host(addr, "GET /api/state", &host), refused, "{host}");
            assert_eq!(
                with_host(addr, "POST /api/reload", &host),
                refused,
                "{host}"
            );
        }
        // the answer: the API's JSON error, its code `misdirected`
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        write!(
            s,
            "GET /healthz HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.contains("\"code\":\"misdirected\""), "{out}");
        assert!(out.contains("DNS rebinding"), "{out}");
        // a configured name (as `[control] hosts` gives it: lower case), any case and port
        names.lock().unwrap().push("headend.lan".to_owned());
        assert_eq!(with_host(addr, "GET /healthz", "Headend.LAN:8090"), ok);
        assert_eq!(with_host(addr, "GET /healthz", "headend.lan."), ok);
        assert_eq!(with_host(addr, "GET /healthz", "other.lan"), refused);
        names.lock().unwrap().clear();
        assert_eq!(with_host(addr, "GET /healthz", "headend.lan"), refused);
        // no Host, two, the authority of an absolute-form target
        assert_eq!(
            status(addr, "GET /healthz HTTP/1.1"),
            "HTTP/1.1 400 Bad Request"
        );
        assert_eq!(status(addr, "GET /healthz HTTP/1.0"), "HTTP/1.0 200 OK");
        assert_eq!(
            status(
                addr,
                "GET /healthz HTTP/1.1\r\nHost: 127.0.0.1\r\nHost: 127.0.0.1"
            ),
            "HTTP/1.1 400 Bad Request"
        );
        assert_eq!(
            with_host(addr, "GET http://evil.example/healthz", "127.0.0.1"),
            refused
        );
        assert_eq!(
            with_host(
                addr,
                &format!("GET http://127.0.0.1:{port}/healthz"),
                "evil.example"
            ),
            ok
        );
        l.retire();
    }

    /// Through `ssh -L 8090:127.0.0.1:8090` (GUIDE §10: how the operator reaches the API on
    /// nixark): sshd connects to the server at 127.0.0.1, and the browser, which asked
    /// `http://127.0.0.1:T/` or `http://localhost:T/` of the tunnel's end, sends that `Host`,
    /// its port the tunnel's (here not the server's, as in `ssh -L 9000:127.0.0.1:8090`).
    /// A forwarder stands in for the tunnel: it pipes each connection to the server.
    #[test]
    fn it_answers_through_an_ssh_tunnel() {
        let l = serve(
            ([127, 0, 0, 1], 0).into(),
            Arc::new(crate::control::Registry::default()),
        )
        .unwrap();
        let server = l.addr();
        let tunnel = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let end = tunnel.local_addr().unwrap();
        std::thread::spawn(move || {
            for c in tunnel.incoming() {
                let Ok(c) = c else { return };
                let s = std::net::TcpStream::connect(server).unwrap();
                let (mut c2, mut s2) = (c.try_clone().unwrap(), s.try_clone().unwrap());
                let (mut c, mut s) = (c, s);
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut c, &mut s);
                    let _ = s.shutdown(std::net::Shutdown::Write);
                });
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut s2, &mut c2);
                    let _ = c2.shutdown(std::net::Shutdown::Write);
                });
            }
        });
        let t = end.port();
        for host in [format!("127.0.0.1:{t}"), format!("localhost:{t}")] {
            assert_eq!(
                with_host(end, "GET /healthz", &host),
                "HTTP/1.1 200 OK",
                "{host}"
            );
            assert_eq!(
                with_host(end, "GET /api/state", &host),
                "HTTP/1.1 200 OK",
                "{host}"
            );
        }
        assert_eq!(
            with_host(end, "GET /healthz", &format!("evil.example:{t}")),
            "HTTP/1.1 421 Misdirected Request"
        );
        l.retire();
    }

    /// Every listener checks the name: the guide's own (`[control] guide_bind`), which a DVR
    /// reads by the host's LAN name once it is configured, and the viewing listener (`[tuner]
    /// bind`). A listener of every address (0.0.0.0) reached on loopback answers to
    /// loopback's names and to its bound literal (`totalblonder --reload` sends `Host:` the
    /// bind as the file has it).
    #[test]
    fn every_listener_answers_only_for_its_names() {
        let names: crate::control::Hosts = Arc::new(|| vec!["headend.lan".to_owned()]);
        let mut guide = crate::control::Registry::pages_only();
        guide.add_page(
            "/guide.xml",
            "application/xml",
            Arc::new(|| Some("<tv/>".to_owned())),
        );
        guide.set_hosts(names.clone());
        let mut viewing = crate::control::Registry::default();
        viewing.set_hosts(names);
        let sites: [Arc<dyn Site>; 2] = [
            Arc::new(guide),
            Arc::new(crate::control::ViewingOnly(Arc::new(viewing))),
        ];
        for (site, path) in sites.into_iter().zip(["/guide.xml", "/api/channels"]) {
            let l = serve(([0, 0, 0, 0], 0).into(), site).unwrap();
            let addr: SocketAddr = ([127, 0, 0, 1], l.addr().port()).into();
            let get = format!("GET {path}");
            for host in ["127.0.0.1", "localhost", "headend.lan:8091", "0.0.0.0:8091"] {
                assert_eq!(
                    with_host(addr, &get, host),
                    "HTTP/1.1 200 OK",
                    "{path} {host}"
                );
            }
            assert_eq!(
                with_host(addr, &get, "evil.example"),
                "HTTP/1.1 421 Misdirected Request",
                "{path}"
            );
            l.retire();
        }
    }

    /// `[control] hosts` as the loader takes a name: a DNS name or an address, no port; lower
    /// case, no trailing dot, IPv6 without brackets.
    #[test]
    fn a_configured_name() {
        for (given, want) in [
            ("Headend.LAN.", Some("headend.lan")),
            ("192.0.2.7", Some("192.0.2.7")),
            ("[2001:DB8::7]", Some("2001:db8::7")),
            ("2001:db8::7", Some("2001:db8::7")),
            ("headend.lan:8090", None),
            ("192.0.2.7:80", None),
            ("", None),
            ("a b", None),
            ("-a.lan", None),
            ("a..lan", None),
            ("*.lan", None),
        ] {
            assert_eq!(host_name(given).as_deref(), want, "{given}");
        }
    }

    /// ARCHITECTURE §1 rule 7 ("the HTTP server is beside the stream"): nothing a mux thread
    /// does waits on this server. A carrier's tap is fed as a mux thread feeds it, with a
    /// viewer joined that never reads; then every thread of the runtime is held for a second
    /// (its workers and its blocking threads all busy, as a server that has stopped). The
    /// feed goes on meanwhile, each turn as short as before: its viewer's ring fills and
    /// drops, and nothing of it waits for the server.
    #[test]
    fn a_stalled_server_holds_up_no_mux() {
        let taps = crate::tuner::Taps::default();
        let mut port = taps.port(crate::ids::CarrierId::new(1));
        let plan = crate::config::TunerPlan {
            bind: None,
            max_viewers: 2,
            ring_packets: 256,
            player_dir: None,
        };
        let addr = crate::tuner::serve_alone(
            &plan,
            taps,
            crate::http_answers::channels(),
            crate::control::SeriesGroup::default(),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let (turns, worst_us) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let (s, t, w) = (stop.clone(), turns.clone(), worst_us.clone());
        let feeder = std::thread::spawn(move || {
            let mut cc = 0u8;
            while !s.load(Ordering::Relaxed) {
                let at = Instant::now();
                if port.poll() {
                    for p in crate::http_answers::turn(cc) {
                        port.feed(&p);
                    }
                    cc = cc.wrapping_add(1);
                }
                w.fetch_max(at.elapsed().as_micros() as u64, Ordering::Relaxed);
                t.fetch_add(1, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(1));
            }
            port.viewers()
        });
        // a viewer that never reads (the head read, then nothing)
        let mut v = std::net::TcpStream::connect(addr).unwrap();
        v.write_all(b"GET /stream/alpha HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
            .unwrap();
        let mut b = [0u8; 64];
        v.read_exact(&mut b).unwrap();
        assert!(b.starts_with(b"HTTP/1.1 200"));
        // every thread of the runtime held for a second
        let rt = runtime().unwrap();
        let held = Arc::new(std::sync::Barrier::new(WORKERS + BLOCKING + 1));
        for _ in 0..WORKERS {
            let h = held.clone();
            rt.spawn(async move {
                h.wait();
                std::thread::sleep(Duration::from_secs(1));
            });
        }
        for _ in 0..BLOCKING {
            let h = held.clone();
            rt.spawn_blocking(move || {
                h.wait();
                std::thread::sleep(Duration::from_secs(1));
            });
        }
        held.wait();
        worst_us.store(0, Ordering::Relaxed);
        let before = turns.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(900));
        let during = turns.load(Ordering::Relaxed) - before;
        let worst = worst_us.load(Ordering::Relaxed);
        stop.store(true, Ordering::Relaxed);
        let viewers = feeder.join().unwrap();
        // (a turn is a millisecond's sleep and a few microseconds of work: on a loaded
        // builder far fewer than 900 are made, but a feed that waited on the server would
        // make none for the second)
        assert!(during >= 50, "{during} turns while the server was held");
        assert!(
            worst < 50_000,
            "a turn took {worst} us while the server was held"
        );
        assert_eq!(viewers, 1, "the viewer stayed joined, its ring dropping");
        drop(v);
    }
}
