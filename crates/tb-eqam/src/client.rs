//! The client: one request at a time, paced, logged in, retried once for reads.
//!
//! It holds up to two sessions (SPEC §10.2 "Logins"). Pages are polled in one session that
//! is kept and reused: the read-only account's where there is one, else the
//! Administrator's. A write and the read of `admin.cgi` are an Administrator's *visit*: log
//! in, read `admin.cgi`, and for a write go on only when that page shows Manual mode
//! (defect B, SPEC §10.3), write and read back; then log out. Without a read-only account the
//! visit uses the one Administrator session the polls use and does not log it out.
//!
//! A visit's login gives way to a person who holds the Administrator session: a read of
//! `admin.cgi` is dropped ([`ReadError::OtherAdmin`]); a write waits
//! [`SessionConfig::yield_to_other_admin`] and then takes the session over. Polls go on
//! meanwhile.
//!
//! The adapter loop is:
//!
//! ```text
//! loop {
//!     match client.next(now()) {
//!         Next::Send(req) => { let r = transport.send(req); events = client.on_response(now(), r) }
//!         Next::WaitUntil(t) => sleep_until(t),
//!         Next::Idle => wait for a job,
//!         Next::AwaitingResponse => unreachable in a synchronous adapter,
//!     }
//! }
//! ```

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use crate::html::Document;
use crate::pages::admin::{AdminPage, ConfigMode};
use crate::pages::debug::DebugPage;
use crate::pages::diagnostic::DiagnosticPage;
use crate::pages::eventlog::EventLogPage;
use crate::pages::qamconfig::QamConfigPage;
use crate::pages::status::StatusPage;
use crate::pages::statusedit::StatusEditPage;
use crate::pages::streaminfo::StreamInfoPage;
use crate::pages::{PageClass, ParseError, classify};
use crate::plan::{RfPlan, StreamTable};
use crate::refusal::{Refusal, RefusalRule, Request, screen};
use crate::request::{ReadPage, RequestDraft, Response, TransportFailure};
use crate::session::{Pacer, Session, SessionConfig, SessionEvent, SessionNeed};
use crate::types::Accounts;
use crate::write::{RfPlanWrite, StreamTableWrite, WriteError, WriteKind, WriteReport, WriteStep};

/// Work for the client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    /// Read and parse a page.
    Read(ReadPage),
    /// Write the stream table (all 16 rows).
    WriteStreams(StreamTable),
    /// Write the RF plan (the four-module sequence).
    WriteRfPlan(RfPlan),
}

/// A parsed page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observation {
    /// `status.cgi`.
    Status(StatusPage),
    /// `statusedit.cgi`.
    StatusEdit(StatusEditPage),
    /// `qamconfig.cgi?slotNumber=m`.
    QamConfig(QamConfigPage),
    /// `streaminfo.cgi`.
    StreamInfo(StreamInfoPage),
    /// `diagnostic.cgi`.
    Diagnostic(DiagnosticPage),
    /// `debug.cgi`.
    Debug(DebugPage),
    /// `errorlog.cgi`.
    EventLog(EventLogPage),
    /// `admin.cgi`.
    Admin(crate::pages::admin::AdminPage),
}

impl Observation {
    /// Parse `body` as `page`.
    pub fn parse(page: ReadPage, body: &[u8]) -> Result<Self, ParseError> {
        Ok(match page {
            ReadPage::Status => Observation::Status(StatusPage::parse(body)?),
            ReadPage::StatusEdit => Observation::StatusEdit(StatusEditPage::parse(body)?),
            ReadPage::QamConfig(m) => {
                let p = QamConfigPage::parse(body)?;
                if p.module != m {
                    return Err(ParseError::structure(
                        "qamconfig.cgi",
                        format!("asked for module {m}, got {}", p.module),
                    ));
                }
                Observation::QamConfig(p)
            }
            ReadPage::StreamInfo => Observation::StreamInfo(StreamInfoPage::parse(body)?),
            ReadPage::Diagnostic => Observation::Diagnostic(DiagnosticPage::parse(body)?),
            ReadPage::Debug => Observation::Debug(DebugPage::parse(body)?),
            ReadPage::EventLog => Observation::EventLog(EventLogPage::parse(body)?),
            ReadPage::Admin => Observation::Admin(crate::pages::admin::AdminPage::parse(body)?),
        })
    }
}

/// Why a read produced no page.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    /// No response (after the one retry).
    #[error("transport: {0}")]
    Transport(TransportFailure),
    /// Non-200 status.
    #[error("HTTP status {0}")]
    Status(u16),
    /// The page did not parse (after one retry for a Modulator Error, one re-login for a
    /// Logged Out page).
    #[error("parse: {0}")]
    Parse(ParseError),
    /// A request was refused (a bug in this crate if it happens).
    #[error("{0}")]
    Refused(Refusal),
    /// `admin.cgi` was not read: a person holds the box's Administrator session, and the
    /// read does not end it.
    #[error("another Administrator is logged in")]
    OtherAdmin,
}

impl ReadError {
    /// The same failure, as the write it stopped reports it.
    fn into_write(self) -> WriteError {
        match self {
            ReadError::Transport(e) => WriteError::Transport(e),
            ReadError::Status(s) => WriteError::Status(s),
            ReadError::Parse(ParseError::LoggedOut) => WriteError::LoggedOut,
            ReadError::Parse(e) => WriteError::Parse(e),
            ReadError::Refused(r) => WriteError::Refused(r),
            ReadError::OtherAdmin => WriteError::LoggedOut,
        }
    }
}

/// What the client reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientEvent {
    /// A page was read.
    Observed(Box<Observation>),
    /// A read failed.
    ReadFailed {
        /// Page.
        page: ReadPage,
        /// Why.
        error: ReadError,
    },
    /// A write finished.
    WriteFinished(WriteReport),
    /// News of the session the pages are polled in.
    Session(SessionEvent),
    /// News of the Administrator's session of a visit, when it is not the polling session.
    AdminSession(SessionEvent),
}

/// What the adapter should do next.
#[derive(Debug)]
pub enum Next<'a> {
    /// Send this request now and pass the result to [`Client::on_response`].
    Send(&'a Request),
    /// Nothing may be sent before this time.
    WaitUntil(Duration),
    /// No work queued.
    Idle,
    /// A request is out; its response has not been fed back.
    AwaitingResponse,
}

/// Client settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    /// Session timing.
    pub session: SessionConfig,
    /// Minimum gap between the end of one request and the start of the next (1 s).
    pub min_gap: Duration,
}

impl Default for ClientConfig {
    fn default() -> Self {
        ClientConfig {
            session: SessionConfig::default(),
            min_gap: Duration::from_secs(1),
        }
    }
}

#[derive(Debug)]
enum Machine {
    Table(Box<StreamTableWrite>),
    Plan(Box<RfPlanWrite>),
}

/// Which session a job is done in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Who {
    /// The polling session.
    Poll,
    /// The Administrator's (the polling one when there is no read-only account).
    Admin,
}

/// The session `job` needs: `admin.cgi` and the writes are the Administrator's.
fn who(job: &Job) -> Who {
    match job {
        Job::Read(ReadPage::Admin) | Job::WriteStreams(_) | Job::WriteRfPlan(_) => Who::Admin,
        Job::Read(_) => Who::Poll,
    }
}

/// The form a write job writes.
fn write_kind(job: &Job) -> Option<WriteKind> {
    match job {
        Job::WriteStreams(_) => Some(WriteKind::StreamTable),
        Job::WriteRfPlan(_) => Some(WriteKind::RfPlan),
        Job::Read(_) => None,
    }
}

#[derive(Debug)]
enum Flight {
    Login(Who),
    Read {
        page: ReadPage,
        attempts: u8,
        relogged: bool,
    },
    AdminPage {
        attempts: u8,
    },
    Write {
        attempts: u8,
    },
    Logout,
}

/// Where an Administrator's visit is.
#[derive(Debug)]
enum Phase {
    /// Logging in (or about to).
    Login,
    /// `admin.cgi` is out.
    AdminPage,
    /// The write's steps.
    Write(Machine),
    /// Done: the session is to be logged out (a dedicated Administrator session only).
    Logout,
}

/// A job done in the Administrator's session: a read of `admin.cgi`, or a write, which reads
/// `admin.cgi` first.
#[derive(Debug)]
struct Visit {
    job: Job,
    phase: Phase,
}

#[derive(Debug)]
enum Current {
    Read { page: ReadPage, relogged: bool },
    Visit(Visit),
}

/// The client state machine.
#[derive(Debug)]
pub struct Client {
    /// The session the pages are polled in, kept for the client's life.
    poll: Session,
    /// The Administrator's session of a visit, logged out after each, when the polls use
    /// the read-only account; `None`: visits use `poll`, which is the Administrator's.
    admin: Option<Session>,
    /// How long a write waits for a person's Administrator session before taking it over.
    yield_to_other_admin: Duration,
    /// A write gave way to a person's Administrator session; until then no write starts,
    /// and after it the next one takes the session over.
    admin_wait: Option<Duration>,
    pacer: Pacer,
    queue: VecDeque<Job>,
    current: Option<Current>,
    prepared: Option<(Request, Flight)>,
    in_flight: Option<(Request, Flight)>,
    refused: BTreeMap<RefusalRule, u64>,
    deferred: Vec<ClientEvent>,
}

impl Client {
    /// A client polling with `accounts`' read-only account where there is one, and visiting
    /// as its Administrator.
    pub fn new(accounts: Accounts, config: ClientConfig) -> Self {
        let Accounts { admin, read_only } = accounts;
        let (poll, admin) = match read_only {
            Some(r) => (
                Session::new(r, config.session.clone()),
                Some(Session::new(admin, config.session.clone())),
            ),
            None => (Session::new(admin, config.session.clone()), None),
        };
        Client {
            poll,
            admin,
            yield_to_other_admin: config.session.yield_to_other_admin,
            admin_wait: None,
            pacer: Pacer::new(config.min_gap),
            queue: VecDeque::new(),
            current: None,
            prepared: None,
            in_flight: None,
            refused: BTreeMap::new(),
            deferred: Vec::new(),
        }
    }

    /// Queue a job. A read already queued is not queued twice.
    pub fn submit(&mut self, job: Job) {
        if matches!(job, Job::Read(_)) && self.queue.contains(&job) {
            return;
        }
        self.queue.push_back(job);
    }

    /// Jobs queued and not started.
    pub fn queued(&self) -> usize {
        self.queue.len()
    }

    /// Whether a job is in progress.
    pub fn busy(&self) -> bool {
        self.current.is_some() || self.in_flight.is_some()
    }

    /// Takes back the queued jobs that need the Administrator (writes and reads of
    /// `admin.cgi`) and have not started, and forgets a wait for a person's Administrator
    /// session: the supervisor was paused. A visit under way finishes.
    pub fn withdraw_admin_jobs(&mut self) -> Vec<Job> {
        self.admin_wait = None;
        let (admin, poll): (VecDeque<Job>, VecDeque<Job>) = std::mem::take(&mut self.queue)
            .into_iter()
            .partition(|j| who(j) == Who::Admin);
        self.queue = poll;
        admin.into()
    }

    /// Events produced outside a response (a job that ended before sending anything).
    pub fn drain_events(&mut self) -> Vec<ClientEvent> {
        std::mem::take(&mut self.deferred)
    }

    /// Refusals so far, by rule (`device_refused_total{rule}`).
    pub fn refused(&self) -> &BTreeMap<RefusalRule, u64> {
        &self.refused
    }

    /// The session the pages are polled in.
    pub fn session(&self) -> &Session {
        &self.poll
    }

    /// The Administrator's session of the visits, when it is not the polling session.
    pub fn admin_session(&self) -> Option<&Session> {
        self.admin.as_ref()
    }

    /// Gives the sessions up at `now` (the adapter is stopping): what was prepared or out is
    /// forgotten, since it names a session, and the logout request of each session held is
    /// returned. The adapter sends them and needs no answer.
    pub fn end(&mut self, now: Duration) -> Vec<Request> {
        self.prepared = None;
        self.in_flight = None;
        self.current = None;
        let mut out = Vec::new();
        let mut refused = Vec::new();
        for s in std::iter::once(&mut self.poll).chain(self.admin.as_mut()) {
            match s.end(now) {
                Ok(Some(r)) => out.push(r),
                Ok(None) => {}
                Err(e) => refused.push(e),
            }
        }
        for e in refused {
            self.note_refusal(&e);
        }
        out
    }

    fn note_refusal(&mut self, r: &Refusal) {
        *self.refused.entry(r.rule).or_insert(0) += 1;
    }

    fn session_mut(&mut self, who: Who) -> &mut Session {
        match (who, self.admin.as_mut()) {
            (Who::Admin, Some(s)) => s,
            _ => &mut self.poll,
        }
    }

    /// A session event, as reported for the session `who` names.
    fn tag(&self, who: Who, e: SessionEvent) -> ClientEvent {
        if who == Who::Admin && self.admin.is_some() {
            ClientEvent::AdminSession(e)
        } else {
            ClientEvent::Session(e)
        }
    }

    /// When `job` may start, if not at `now`.
    fn blocked_until(&self, job: &Job, now: Duration) -> Option<Duration> {
        if write_kind(job).is_some()
            && let Some(u) = self.admin_wait
            && now < u
        {
            return Some(u);
        }
        match (who(job), &self.admin) {
            (Who::Admin, Some(s)) => s.waiting_until(now),
            _ => self.poll.waiting_until(now),
        }
    }

    /// Start the first queued job that may start now, or say when one may.
    fn pick(&mut self, now: Duration) -> Result<(), Next<'static>> {
        let i = self
            .queue
            .iter()
            .position(|job| self.blocked_until(job, now).is_none());
        let Some(job) = i.and_then(|i| self.queue.remove(i)) else {
            let t = self
                .queue
                .iter()
                .filter_map(|j| self.blocked_until(j, now))
                .min();
            return Err(t.map_or(Next::Idle, Next::WaitUntil));
        };
        self.current = Some(match job {
            Job::Read(page) if page != ReadPage::Admin => Current::Read {
                page,
                relogged: false,
            },
            job => {
                // A dedicated session gives way to a person, except for the write whose
                // wait for them is over.
                let take_over =
                    write_kind(&job).is_some() && self.admin_wait.is_some_and(|u| now >= u);
                if let Some(s) = self.admin.as_mut() {
                    s.set_polite(!take_over);
                }
                Current::Visit(Visit {
                    job,
                    phase: Phase::Login,
                })
            }
        });
        Ok(())
    }

    /// The visit is over: log the dedicated session out next, or be done.
    fn finish_visit(&mut self, job: Job) {
        self.current = if self.admin.is_some() {
            Some(Current::Visit(Visit {
                job,
                phase: Phase::Logout,
            }))
        } else {
            None
        };
    }

    /// The visit's `admin.cgi` read failed with `error`: report it as the job's failure.
    fn visit_failed(&mut self, job: Job, error: ReadError, events: &mut Vec<ClientEvent>) {
        match (&job, write_kind(&job)) {
            (_, Some(kind)) => events.push(ClientEvent::WriteFinished(WriteReport::unstarted(
                kind,
                WriteError::AdminPage(Box::new(error.into_write())),
            ))),
            (Job::Read(page), None) => events.push(ClientEvent::ReadFailed { page: *page, error }),
            // (no job is neither)
            (_, None) => {}
        }
        self.finish_visit(job);
    }

    /// Fill `prepared` with the next request, or say why there is none. A read job is built
    /// once its session exists; a visit reads `admin.cgi` once the Administrator's session
    /// exists, and a write starts its step machine with the session id it keeps for its
    /// whole run.
    fn prepare(&mut self, now: Duration) -> Option<Next<'static>> {
        loop {
            if self.current.is_none()
                && let Err(early) = self.pick(now)
            {
                return Some(early);
            }
            if let Some(Current::Visit(Visit {
                phase: Phase::Logout,
                ..
            })) = &self.current
            {
                self.current = None;
                let end = self.admin.as_mut().map(|s| s.end(now));
                match end {
                    Some(Ok(Some(r))) => {
                        self.prepared = Some((r, Flight::Logout));
                        return None;
                    }
                    Some(Err(e)) => self.note_refusal(&e),
                    _ => {}
                }
                continue;
            }
            let w = match &self.current {
                Some(Current::Read { .. }) => Who::Poll,
                Some(Current::Visit(_)) => Who::Admin,
                None => continue,
            };
            let id = match self.session_mut(w).need(now) {
                Ok(SessionNeed::Ready(id)) => id,
                Ok(SessionNeed::Send(r)) => {
                    self.prepared = Some((r, Flight::Login(w)));
                    return None;
                }
                Ok(SessionNeed::Pending) => return Some(Next::AwaitingResponse),
                Ok(SessionNeed::WaitUntil(_)) => {
                    // The session backs off (a failed login) or yields: the job waits in the
                    // queue, and the other session's jobs go on.
                    let job = match self.current.take() {
                        Some(Current::Read { page, .. }) => Job::Read(page),
                        Some(Current::Visit(v)) => v.job,
                        None => continue,
                    };
                    self.queue.push_front(job);
                    continue;
                }
                Err(e) => {
                    self.note_refusal(&e);
                    let mut ev = Vec::new();
                    match self.current.take() {
                        Some(Current::Read { page, .. }) => ev.push(ClientEvent::ReadFailed {
                            page,
                            error: ReadError::Refused(e),
                        }),
                        Some(Current::Visit(v)) => {
                            self.visit_failed(v.job, ReadError::Refused(e), &mut ev);
                            // (no session was held: nothing to log out)
                            self.current = None;
                        }
                        None => {}
                    }
                    self.deferred.extend(ev);
                    continue;
                }
            };
            match self.current.take() {
                Some(Current::Read { page, relogged }) => {
                    match screen(RequestDraft::read(page, &id)) {
                        Ok(r) => {
                            self.current = Some(Current::Read { page, relogged });
                            self.prepared = Some((
                                r,
                                Flight::Read {
                                    page,
                                    attempts: 1,
                                    relogged,
                                },
                            ));
                            return None;
                        }
                        Err(e) => {
                            self.note_refusal(&e);
                            self.deferred.push(ClientEvent::ReadFailed {
                                page,
                                error: ReadError::Refused(e),
                            });
                        }
                    }
                }
                Some(Current::Visit(Visit {
                    job,
                    phase: Phase::Login,
                })) => match screen(RequestDraft::read(ReadPage::Admin, &id)) {
                    Ok(r) => {
                        self.current = Some(Current::Visit(Visit {
                            job,
                            phase: Phase::AdminPage,
                        }));
                        self.prepared = Some((r, Flight::AdminPage { attempts: 1 }));
                        return None;
                    }
                    Err(e) => {
                        self.note_refusal(&e);
                        let mut ev = Vec::new();
                        self.visit_failed(job, ReadError::Refused(e), &mut ev);
                        self.deferred.extend(ev);
                    }
                },
                // A visit's later steps are prepared by `on_response`, so a visit without a
                // pending step cannot occur here; if it ever did, report it rather than lose
                // it.
                Some(Current::Visit(Visit { job, phase })) => {
                    let report = match phase {
                        Phase::Write(Machine::Table(mut w)) => Some(w.abandon()),
                        Phase::Write(Machine::Plan(mut w)) => Some(w.abandon()),
                        _ => write_kind(&job)
                            .map(|k| WriteReport::unstarted(k, WriteError::Abandoned)),
                    };
                    match (report, &job) {
                        (Some(r), _) => self.deferred.push(ClientEvent::WriteFinished(r)),
                        (None, Job::Read(page)) => self.deferred.push(ClientEvent::ReadFailed {
                            page: *page,
                            error: ReadError::Parse(ParseError::LoggedOut),
                        }),
                        (None, _) => {}
                    }
                    self.finish_visit(job);
                }
                None => {}
            }
        }
    }

    /// What to do at `now`.
    pub fn next(&mut self, now: Duration) -> Next<'_> {
        if self.in_flight.is_some() {
            return Next::AwaitingResponse;
        }
        if self.prepared.is_none()
            && let Some(early) = self.prepare(now)
        {
            return early;
        }
        match self.pacer.ready_at() {
            Some(t) if now >= t => {
                self.in_flight = self.prepared.take();
                self.pacer.started();
                match &self.in_flight {
                    Some((r, _)) => Next::Send(r),
                    None => Next::Idle,
                }
            }
            Some(t) => Next::WaitUntil(t),
            None => Next::AwaitingResponse,
        }
    }

    /// Feed the result of the request handed out by [`Client::next`].
    pub fn on_response(
        &mut self,
        now: Duration,
        result: Result<Response, TransportFailure>,
    ) -> Vec<ClientEvent> {
        self.pacer.finished(now);
        let Some((request, flight)) = self.in_flight.take() else {
            return std::mem::take(&mut self.deferred);
        };
        let mut events = std::mem::take(&mut self.deferred);
        let logged_out = match &result {
            Ok(r) => {
                r.status == 200
                    && Document::parse(&r.body).is_ok_and(|d| classify(&d) == PageClass::LoggedOut)
            }
            Err(_) => false,
        };
        match flight {
            Flight::Login(w) => self.on_login(now, w, result.as_ref(), &mut events),
            // (the answer to a logout says nothing that matters)
            Flight::Logout => {}
            Flight::Read {
                page,
                attempts,
                relogged,
            } => {
                if logged_out {
                    let ev = self.poll.logged_out(now);
                    events.extend(ev.into_iter().map(ClientEvent::Session));
                    if relogged {
                        self.current = None;
                        events.push(ClientEvent::ReadFailed {
                            page,
                            error: ReadError::Parse(ParseError::LoggedOut),
                        });
                    } else {
                        // Log in again and repeat the read once.
                        self.current = Some(Current::Read {
                            page,
                            relogged: true,
                        });
                    }
                    return events;
                }
                let retry = |this: &mut Self, request: Request| {
                    this.prepared = Some((
                        request,
                        Flight::Read {
                            page,
                            attempts: attempts + 1,
                            relogged,
                        },
                    ));
                };
                match result {
                    Err(e) => {
                        if attempts < 2 && request.retryable() {
                            retry(self, request);
                        } else {
                            self.current = None;
                            events.push(ClientEvent::ReadFailed {
                                page,
                                error: ReadError::Transport(e),
                            });
                        }
                    }
                    Ok(resp) if resp.status != 200 => {
                        self.current = None;
                        events.push(ClientEvent::ReadFailed {
                            page,
                            error: ReadError::Status(resp.status),
                        });
                    }
                    Ok(resp) => {
                        self.poll.touch(now);
                        match Observation::parse(page, &resp.body) {
                            Ok(o) => {
                                self.current = None;
                                events.push(ClientEvent::Observed(Box::new(o)));
                            }
                            Err(ParseError::ModulatorError) if attempts < 2 => retry(self, request),
                            Err(e) => {
                                self.current = None;
                                events.push(ClientEvent::ReadFailed {
                                    page,
                                    error: ReadError::Parse(e),
                                });
                            }
                        }
                    }
                }
            }
            Flight::AdminPage { attempts } => {
                let Some(Current::Visit(Visit { job, .. })) = self.current.take() else {
                    return events;
                };
                if logged_out {
                    let ev = self.session_mut(Who::Admin).logged_out(now);
                    events.extend(ev.into_iter().map(|e| self.tag(Who::Admin, e)));
                    self.visit_failed(job, ReadError::Parse(ParseError::LoggedOut), &mut events);
                    return events;
                }
                let retry = |this: &mut Self, job: Job, request: Request| {
                    this.current = Some(Current::Visit(Visit {
                        job,
                        phase: Phase::AdminPage,
                    }));
                    this.prepared = Some((
                        request,
                        Flight::AdminPage {
                            attempts: attempts + 1,
                        },
                    ));
                };
                match result {
                    Err(_) if attempts < 2 && request.retryable() => retry(self, job, request),
                    Err(e) => self.visit_failed(job, ReadError::Transport(e), &mut events),
                    Ok(resp) if resp.status != 200 => {
                        self.visit_failed(job, ReadError::Status(resp.status), &mut events)
                    }
                    Ok(resp) => {
                        self.session_mut(Who::Admin).touch(now);
                        match AdminPage::parse(&resp.body) {
                            Ok(page) => {
                                let mode = page.config_mode;
                                events.push(ClientEvent::Observed(Box::new(Observation::Admin(
                                    page,
                                ))));
                                self.after_admin_page(job, mode, &mut events);
                            }
                            Err(ParseError::ModulatorError) if attempts < 2 => {
                                retry(self, job, request)
                            }
                            Err(e) => self.visit_failed(job, ReadError::Parse(e), &mut events),
                        }
                    }
                }
            }
            Flight::Write { attempts } => {
                if logged_out {
                    let ev = self.session_mut(Who::Admin).logged_out(now);
                    events.extend(ev.into_iter().map(|e| self.tag(Who::Admin, e)));
                } else if result.as_ref().is_ok_and(|r| r.status == 200) {
                    self.session_mut(Who::Admin).touch(now);
                }
                // One retry of a read step after a timeout; never of a post.
                if result.is_err() && attempts < 2 && request.retryable() {
                    self.prepared = Some((
                        request,
                        Flight::Write {
                            attempts: attempts + 1,
                        },
                    ));
                    return events;
                }
                let Some(Current::Visit(Visit {
                    job,
                    phase: Phase::Write(mut m),
                })) = self.current.take()
                else {
                    return events;
                };
                let step = match &mut m {
                    Machine::Table(w) => w.on_response(result.as_ref()),
                    Machine::Plan(w) => w.on_response(result.as_ref()),
                };
                match step {
                    WriteStep::Send(r) => {
                        self.current = Some(Current::Visit(Visit {
                            job,
                            phase: Phase::Write(m),
                        }));
                        self.prepared = Some((r, Flight::Write { attempts: 1 }));
                    }
                    WriteStep::Done(report) => {
                        events.push(ClientEvent::WriteFinished(report));
                        self.finish_visit(job);
                    }
                }
            }
        }
        events
    }

    /// A login response of session `w`.
    fn on_login(
        &mut self,
        now: Duration,
        w: Who,
        result: Result<&Response, &TransportFailure>,
        events: &mut Vec<ClientEvent>,
    ) {
        let (next, ev) = self.session_mut(w).on_login_response(now, result);
        if let Some(r) = next {
            self.prepared = Some((r, Flight::Login(w)));
        }
        let dedicated = w == Who::Admin && self.admin.is_some();
        let mut gave_way = false;
        for e in ev {
            if e == SessionEvent::OtherAdminPresent {
                gave_way = true;
                continue;
            }
            if dedicated && e == SessionEvent::LoggedIn {
                self.admin_wait = None;
            }
            events.push(self.tag(w, e));
        }
        if !gave_way {
            return;
        }
        // A person holds the Administrator session: a read of admin.cgi is dropped; a write
        // waits for them, then takes the session over.
        let Some(Current::Visit(Visit { job, .. })) = self.current.take() else {
            return;
        };
        if write_kind(&job).is_some() {
            let until = now.saturating_add(self.yield_to_other_admin);
            self.admin_wait = Some(until);
            self.queue.push_front(job);
            events.push(ClientEvent::AdminSession(
                SessionEvent::YieldingToOtherAdmin { until },
            ));
        } else if let Job::Read(page) = job {
            events.push(ClientEvent::ReadFailed {
                page,
                error: ReadError::OtherAdmin,
            });
        }
    }

    /// `admin.cgi` was read in the visit's session and shows `mode`: a read is done; a write
    /// starts, in that same session, only when the mode is Manual (defect B, SPEC §10.3).
    fn after_admin_page(
        &mut self,
        job: Job,
        mode: Option<ConfigMode>,
        events: &mut Vec<ClientEvent>,
    ) {
        let Some(kind) = write_kind(&job) else {
            self.finish_visit(job);
            return;
        };
        let id = self.session_mut(Who::Admin).id().cloned();
        let (Some(id), Some(ConfigMode::Manual)) = (id, mode) else {
            let e = if mode == Some(ConfigMode::Manual) {
                WriteError::AdminPage(Box::new(WriteError::LoggedOut))
            } else {
                WriteError::NotManualMode(mode)
            };
            events.push(ClientEvent::WriteFinished(WriteReport::unstarted(kind, e)));
            self.finish_visit(job);
            return;
        };
        let (machine, step) = match &job {
            Job::WriteStreams(t) => {
                let (m, step) = StreamTableWrite::start(t.clone(), id);
                (Machine::Table(Box::new(m)), step)
            }
            Job::WriteRfPlan(p) => {
                let (m, step) = RfPlanWrite::start(*p, id);
                (Machine::Plan(Box::new(m)), step)
            }
            Job::Read(_) => {
                self.finish_visit(job);
                return;
            }
        };
        match step {
            WriteStep::Send(r) => {
                self.prepared = Some((r, Flight::Write { attempts: 1 }));
                self.current = Some(Current::Visit(Visit {
                    job,
                    phase: Phase::Write(machine),
                }));
            }
            WriteStep::Done(report) => {
                events.push(ClientEvent::WriteFinished(report));
                self.finish_visit(job);
            }
        }
    }
}
