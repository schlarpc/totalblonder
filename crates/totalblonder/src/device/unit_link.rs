//! Telnet and FTP to the modulator, for the program-table patch (SPEC §10.4): the bytes of
//! what `tb_eqam::table_patch` decides, and nothing of its own.
//!
//! [`UnitLink::perform`] carries out one [`Operation`] as its [`Wire`] says and gives back
//! what the unit answered. It does not look at the answers beyond finding where one ends (a
//! prompt, an FTP reply code), builds no command and no path, and can be given nothing to
//! send but an `Operation`, which only a `tb_eqam::table_patch::Run` can make.
//!
//! Both protocols are clear text: the Administrator's password crosses the network between
//! the server and the unit's control port at every visit (GUIDE §9). It is written to the
//! two sockets and nowhere else: no error, log line or metric of this module holds it.
//!
//! The unit is not trusted to answer, to answer briefly or to answer in time: every operation
//! has one deadline for all of it, and a bound on what is read.
//!
//! Sessions. The unit's `inetd` starts one `telnetd` or `ftpd` per connection and nothing is
//! known to limit them, but each is a process on a 128 MB machine without memory protection,
//! and `inetd` refuses port 21 for about a minute after many connections in a row
//! (notes/device.md §8). A visit is one telnet session and one FTP session per file (three,
//! or five when it writes), each closed when its operation ends; the telnet session is
//! closed by the run's last operation, and by [`UnitLink`]'s drop on every other path.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use tb_eqam::table_patch::{LinkFailure, Operation, Reply, Report, Run, Wire};

use super::{CONNECT_TIMEOUT, Timed};

/// The time a telnet login or command, or one FTP transfer, may take in all.
const OPERATION_TIME: Duration = Duration::from_secs(20);
/// The same once the server is stopping, or the visit has used up its time: the visit goes
/// to its cleanup and must not hold the stop.
const HURRIED_TIME: Duration = Duration::from_secs(3);
/// The time a whole visit may take before it is told to stop (a visit takes a few seconds).
const VISIT_TIME: Duration = Duration::from_secs(120);
/// A telnet answer is over when its end is a prompt and nothing has come for this long (the
/// rule and the time of `tools/tablepatch/apply.py`, which has run against the unit).
const QUIET: Duration = Duration::from_millis(500);
/// The longest line of an FTP reply that is read, and the most lines of one reply.
const FTP_LINE: usize = 512;
const FTP_LINES: usize = 32;

fn failure(e: std::io::Error) -> LinkFailure {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => LinkFailure::Timeout,
        _ => LinkFailure::Connection(e.to_string()),
    }
}

fn left(deadline: Instant) -> Result<Duration, LinkFailure> {
    let d = deadline.saturating_duration_since(Instant::now());
    if d.is_zero() {
        Err(LinkFailure::Timeout)
    } else {
        Ok(d)
    }
}

/// Where telnet's option negotiation stands between two reads.
#[derive(Clone, Copy)]
enum Iac {
    Data,
    /// After IAC (255).
    Command,
    /// After IAC and WILL, WONT, DO or DONT.
    Option(u8),
}

/// The open telnet session.
struct Telnet {
    stream: TcpStream,
    iac: Iac,
}

impl Telnet {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), LinkFailure> {
        self.stream
            .set_write_timeout(Some(left(deadline)?))
            .map_err(failure)?;
        self.stream.write_all(bytes).map_err(failure)
    }

    /// Takes telnet's control sequences out of `raw`, answers each offer and request (the
    /// unit may echo and suppress go-ahead; everything else is declined), and appends the
    /// rest to `text`.
    fn filter(
        &mut self,
        raw: &[u8],
        text: &mut Vec<u8>,
        deadline: Instant,
    ) -> Result<(), LinkFailure> {
        const IAC: u8 = 255;
        const WILL: u8 = 251;
        const WONT: u8 = 252;
        const DO: u8 = 253;
        const DONT: u8 = 254;
        let mut answer = Vec::new();
        for &b in raw {
            self.iac = match (self.iac, b) {
                (Iac::Data, IAC) => Iac::Command,
                (Iac::Data, _) => {
                    text.push(b);
                    Iac::Data
                }
                (Iac::Command, WILL..=DONT) => Iac::Option(b),
                (Iac::Command, _) => Iac::Data,
                (Iac::Option(verb), option) => {
                    let reply = match verb {
                        WILL if option == 1 || option == 3 => DO,
                        WILL | WONT => DONT,
                        _ => WONT,
                    };
                    answer.extend([IAC, reply, option]);
                    Iac::Data
                }
            };
        }
        if answer.is_empty() {
            Ok(())
        } else {
            self.write(&answer, deadline)
        }
    }

    /// Reads until the text ends in one of `ends` (spaces after it apart) and nothing more
    /// has come for [`QUIET`], or the unit closes. The text, and whether it ended so.
    fn read_until(
        &mut self,
        ends: &[&[u8]],
        limit: usize,
        deadline: Instant,
    ) -> Result<(Vec<u8>, bool), LinkFailure> {
        let mut text = Vec::new();
        let mut buf = [0u8; 4096];
        let at_end = |t: &[u8]| {
            let t = t.trim_ascii_end();
            ends.iter().any(|e| t.ends_with(e))
        };
        loop {
            let wait = left(deadline)?.min(QUIET);
            self.stream.set_read_timeout(Some(wait)).map_err(failure)?;
            match self.stream.read(&mut buf) {
                Ok(0) => return Ok((text, false)),
                Ok(n) => {
                    self.filter(&buf[..n], &mut text, deadline)?;
                    if text.len() > limit {
                        return Err(LinkFailure::TooLong);
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    if at_end(&text) {
                        return Ok((text, true));
                    }
                }
                Err(e) => return Err(failure(e)),
            }
        }
    }

    fn line(&mut self, line: &str, deadline: Instant) -> Result<(), LinkFailure> {
        let mut bytes = Vec::with_capacity(line.len() + 2);
        bytes.extend(line.as_bytes());
        bytes.extend(b"\r\n");
        self.write(&bytes, deadline)
    }
}

/// The telnet and FTP ports of one modulator, and the telnet session while a visit has one.
pub struct UnitLink {
    telnet: SocketAddr,
    ftp: SocketAddr,
    session: Option<Telnet>,
}

impl UnitLink {
    /// The link to the unit whose web interface is at `base` (`http://host[:port]`): its
    /// ports 23 and 21.
    pub fn new(base: &str) -> std::io::Result<Self> {
        let host = url::Url::parse(base)
            .ok()
            .and_then(|u| u.host_str().map(str::to_owned))
            .ok_or_else(|| std::io::Error::other("no host"))?;
        let resolve = |port: u16| {
            (host.as_str(), port)
                .to_socket_addrs()?
                .next()
                .ok_or_else(|| std::io::Error::other("no address"))
        };
        Ok(UnitLink::at(resolve(23)?, resolve(21)?))
    }

    /// A link to these two addresses (a unit that is not on the standard ports: a test's).
    pub fn at(telnet: SocketAddr, ftp: SocketAddr) -> Self {
        UnitLink {
            telnet,
            ftp,
            session: None,
        }
    }

    /// Carries out one operation; `hurried` gives it [`HURRIED_TIME`] instead of
    /// [`OPERATION_TIME`].
    pub fn perform(&mut self, op: &Operation, hurried: bool) -> Result<Reply, LinkFailure> {
        let time = if hurried {
            HURRIED_TIME
        } else {
            OPERATION_TIME
        };
        let deadline = Instant::now() + time;
        match op.wire() {
            Wire::TelnetLogin {
                user,
                password,
                limit,
            } => {
                self.hang_up();
                let wait = left(deadline)?.min(CONNECT_TIMEOUT);
                let stream = TcpStream::connect_timeout(&self.telnet, wait).map_err(failure)?;
                let t = self.session.insert(Telnet {
                    stream,
                    iac: Iac::Data,
                });
                let closed = || LinkFailure::Connection("closed before the login".into());
                if !t.read_until(&[b"login:"], limit, deadline)?.1 {
                    return Err(closed());
                }
                t.line(user, deadline)?;
                if !t.read_until(&[b"assword:"], limit, deadline)?.1 {
                    return Err(closed());
                }
                t.line(password, deadline)?;
                // the shell's prompt, or the login prompt again
                let (text, _) = t.read_until(&[b">", b"login:"], limit, deadline)?;
                Ok(Reply::Text(String::from_utf8_lossy(&text).into_owned()))
            }
            Wire::TelnetLine { line, limit } => {
                let t = self
                    .session
                    .as_mut()
                    .ok_or_else(|| LinkFailure::Connection("no telnet session".into()))?;
                t.line(line, deadline)?;
                let (text, _) = t.read_until(&[b">"], limit, deadline)?;
                Ok(Reply::Text(String::from_utf8_lossy(&text).into_owned()))
            }
            Wire::TelnetClose { line } => {
                if let (Some(line), Some(t)) = (line, self.session.as_mut()) {
                    let _ = t.line(line, Instant::now() + HURRIED_TIME);
                }
                self.hang_up();
                Ok(Reply::Done)
            }
            Wire::FtpRetrieve {
                user,
                password,
                path,
                limit,
            } => ftp(
                &self.ftp,
                (user, password),
                path,
                Transfer::Retrieve(limit),
                deadline,
            ),
            Wire::FtpStore {
                user,
                password,
                path,
                data,
            } => ftp(
                &self.ftp,
                (user, password),
                path,
                Transfer::Store(data),
                deadline,
            ),
        }
    }

    /// Closes the telnet session, if one is open.
    pub fn hang_up(&mut self) {
        if let Some(t) = self.session.take() {
            let _ = t.stream.shutdown(Shutdown::Both);
        }
    }

    /// A whole visit: every operation `run` asks for, to its report. When `stopping` turns
    /// true, or the visit has taken [`VISIT_TIME`], the run is told to stop: it removes what
    /// it uploaded, closes and ends, each remaining operation within [`HURRIED_TIME`].
    pub fn visit(&mut self, mut run: Run, stopping: &dyn Fn() -> bool) -> Report {
        let started = Instant::now();
        let mut hurried = false;
        loop {
            if !hurried && (stopping() || started.elapsed() > VISIT_TIME) {
                run.abort();
                hurried = true;
            }
            let Some(op) = run.next_operation() else {
                break;
            };
            let reply = self.perform(&op, hurried);
            tracing::debug!(
                op = op.describe(),
                ok = reply.is_ok(),
                "device: program-table patch"
            );
            run.on_reply(reply);
        }
        self.hang_up();
        run.finish()
    }
}

impl Drop for UnitLink {
    fn drop(&mut self) {
        self.hang_up();
    }
}

enum Transfer<'a> {
    Retrieve(usize),
    Store(&'a [u8]),
}

/// One reply of the FTP server: its code and its last line.
fn ftp_reply(
    control: &mut BufReader<Timed>,
    step: &'static str,
) -> Result<(u16, String), LinkFailure> {
    for _ in 0..FTP_LINES {
        let mut line = Vec::new();
        let n = control
            .by_ref()
            .take(FTP_LINE as u64)
            .read_until(b'\n', &mut line)
            .map_err(failure)?;
        if n == 0 {
            return Err(LinkFailure::Ftp { step, code: 0 });
        }
        // `ddd text` ends a reply; `ddd-text` and anything else is a line of a longer one
        if let [a, b, c, b' ' | b'\r' | b'\n', ..] = line.as_slice()
            && [a, b, c].iter().all(|d| d.is_ascii_digit())
        {
            let code = [a, b, c]
                .iter()
                .fold(0u16, |n, d| n * 10 + u16::from(**d - b'0'));
            return Ok((code, String::from_utf8_lossy(&line).into_owned()));
        }
    }
    Err(LinkFailure::Ftp { step, code: 0 })
}

/// Sends one FTP command and requires one of `codes` in answer.
fn ftp_command(
    control: &mut BufReader<Timed>,
    step: &'static str,
    command: &str,
    codes: &[u16],
) -> Result<String, LinkFailure> {
    let line = format!("{command}\r\n");
    control
        .get_mut()
        .write_all(line.as_bytes())
        .map_err(failure)?;
    let (code, text) = ftp_reply(control, step)?;
    if codes.contains(&code) {
        Ok(text)
    } else {
        Err(LinkFailure::Ftp { step, code })
    }
}

/// One FTP session: log in, binary mode, passive, one transfer, quit.
fn ftp(
    addr: &SocketAddr,
    (user, password): (&str, &str),
    path: &'static str,
    transfer: Transfer<'_>,
    deadline: Instant,
) -> Result<Reply, LinkFailure> {
    let mut control = BufReader::new(Timed::connect(addr, deadline).map_err(failure)?);
    let (code, _) = ftp_reply(&mut control, "greeting")?;
    if code != 220 {
        return Err(LinkFailure::Ftp {
            step: "greeting",
            code,
        });
    }
    ftp_command(&mut control, "USER", &format!("USER {user}"), &[331, 230])?;
    ftp_command(&mut control, "PASS", &format!("PASS {password}"), &[230])?;
    ftp_command(&mut control, "TYPE", "TYPE I", &[200])?;
    let pasv = ftp_command(&mut control, "PASV", "PASV", &[227])?;
    // `227 ... (h1,h2,h3,h4,p1,p2)`: the port. The address is the unit's own, whatever the
    // reply names: the data connection goes where the control connection went.
    let port = pasv
        .split_once('(')
        .and_then(|(_, rest)| rest.split_once(')'))
        .and_then(|(numbers, _)| {
            let n: Vec<u8> = numbers
                .split(',')
                .map(|x| x.trim().parse().ok())
                .collect::<Option<_>>()?;
            (n.len() == 6).then(|| u16::from(n[4]) << 8 | u16::from(n[5]))
        })
        .ok_or(LinkFailure::Ftp {
            step: "PASV",
            code: 227,
        })?;
    let mut data = Timed::connect(&SocketAddr::new(addr.ip(), port), deadline).map_err(failure)?;
    let reply = match transfer {
        Transfer::Retrieve(limit) => {
            ftp_command(&mut control, "RETR", &format!("RETR {path}"), &[150, 125])?;
            let mut bytes = Vec::new();
            let mut buf = [0u8; 16 << 10];
            loop {
                match data.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => bytes.extend_from_slice(&buf[..n]),
                    Err(e) => return Err(failure(e)),
                }
                if bytes.len() > limit {
                    return Err(LinkFailure::TooLong);
                }
            }
            Reply::Bytes(bytes)
        }
        Transfer::Store(bytes) => {
            ftp_command(&mut control, "STOR", &format!("STOR {path}"), &[150, 125])?;
            data.write_all(bytes).map_err(failure)?;
            Reply::Done
        }
    };
    // (closing the data connection is what ends the transfer)
    drop(data);
    let (code, _) = ftp_reply(&mut control, "transfer")?;
    if code != 226 && code != 250 {
        return Err(LinkFailure::Ftp {
            step: "transfer",
            code,
        });
    }
    let _ = control.get_mut().write_all(b"QUIT\r\n");
    Ok(reply)
}
