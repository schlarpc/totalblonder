//! Everything the server can ever do on the unit's telnet and FTP ports: a closed set.
//!
//! Telnet and FTP log in as root, so what is sent there is bounded the way the web requests
//! are (`crate::refusal`): the adapter can only carry out an [`Operation`], an `Operation`
//! can only be made by this module's [`super::Run`], and the run can only make these:
//!
//! | Channel | What is sent |
//! |---|---|
//! | Telnet | the Administrator's user name and password, at the login prompts |
//! | Telnet | `ls /tmp` |
//! | Telnet | `cat /proc/version` |
//! | Telnet | `cat /etc/version` |
//! | Telnet | `ps` |
//! | Telnet | `cat /proc/<pid>/maps`, the pid one to five digits read from `ps` |
//! | Telnet | `chmod 755 /tmp/pokeword` |
//! | Telnet | `/tmp/pokeword` |
//! | Telnet | `/tmp/pokeword w` |
//! | Telnet | `rm /tmp/pokeword` |
//! | Telnet | `exit` |
//! | FTP | `RETR /bin/mux_sync` |
//! | FTP | `STOR /tmp/pokeword`, the embedded tool with its parameter block filled in |
//! | FTP | `RETR /tmp/pokeword` |
//!
//! There is no operation that takes a command line or a path from a caller, a file or the
//! unit. A command that kills or starts a process, a reboot, and a write to any path but
//! `/tmp/pokeword` (the RAM file system) are not in the set and cannot be put there from
//! outside this file.
//!
//! ```compile_fail
//! // An operation cannot be built by hand: its content is private to the module.
//! let op = tb_eqam::table_patch::Operation { op: todo!() };
//! ```
//!
//! ```compile_fail
//! // Nor can a command be named from outside.
//! let c = tb_eqam::table_patch::ops::Command::RunToolWrite;
//! ```

use std::fmt;

use crate::types::Credentials;

/// The tool's path on the unit: the RAM file system, gone at a boot.
pub(crate) const TOOL_PATH: &str = "/tmp/pokeword";
/// The tool's name in a listing of `/tmp`.
pub(crate) const TOOL_NAME: &str = "pokeword";
/// The binary whose hash is checked.
pub(crate) const MUX_SYNC_PATH: &str = "/bin/mux_sync";

/// The most text read as the answer to one telnet line (the longest seen is `ps`, 2 KB).
const TEXT_LIMIT: usize = 64 << 10;

/// A process id as `ps` prints it: 1 to 99,999.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pid(u32);

impl Pid {
    /// A pid from its digits.
    pub(crate) fn parse(s: &str) -> Option<Pid> {
        if s.is_empty() || s.len() > 5 || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok().filter(|n| *n >= 1).map(Pid)
    }
}

/// A telnet command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    /// `ls /tmp`.
    ListTmp,
    /// `cat /proc/version`.
    ProcVersion,
    /// `cat /etc/version`.
    EtcVersion,
    /// `ps`.
    Ps,
    /// `cat /proc/<pid>/maps`.
    Maps(Pid),
    /// `chmod 755 /tmp/pokeword`.
    MakeToolExecutable,
    /// `/tmp/pokeword`: the tool without its argument. It cannot write.
    RunTool,
    /// `/tmp/pokeword w`: with its argument. It writes if its image's mode word allows it too.
    RunToolWrite,
    /// `rm /tmp/pokeword`.
    RemoveTool,
}

impl Command {
    /// The line, as it is sent.
    pub(crate) fn line(self) -> String {
        match self {
            Command::ListTmp => "ls /tmp".into(),
            Command::ProcVersion => "cat /proc/version".into(),
            Command::EtcVersion => "cat /etc/version".into(),
            Command::Ps => "ps".into(),
            Command::Maps(pid) => format!("cat /proc/{}/maps", pid.0),
            Command::MakeToolExecutable => format!("chmod 755 {TOOL_PATH}"),
            Command::RunTool => TOOL_PATH.into(),
            Command::RunToolWrite => format!("{TOOL_PATH} w"),
            Command::RemoveTool => format!("rm {TOOL_PATH}"),
        }
    }
}

/// A file fetched over FTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fetch {
    /// `/bin/mux_sync`.
    MuxSync,
    /// `/tmp/pokeword`, to compare with what was stored.
    Tool,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) enum Op {
    /// Open the telnet session and log in.
    Login(Credentials),
    /// One command line on the open session.
    Shell(Command, String),
    /// One FTP session: fetch a file.
    Fetch(Fetch, Credentials),
    /// One FTP session: store the tool.
    Store(Vec<u8>, super::tool::Mode, Credentials),
    /// End the telnet session, with `exit` when it is logged in.
    Close { logged_in: bool },
}

/// One thing to do on the unit. Only a [`super::Run`] makes one; the adapter carries it out
/// as [`Operation::wire`] says and gives the answer back.
#[derive(Clone, PartialEq, Eq)]
pub struct Operation {
    op: Op,
}

/// What the adapter does for an [`Operation`]. The strings are this module's; the adapter adds
/// nothing to them but the line ends and the protocol around them.
pub enum Wire<'a> {
    /// Connect to the telnet port. Send `user` when `login:` is asked and `password` when
    /// `Password:` is asked; answer with the text that follows, up to the shell's prompt.
    TelnetLogin {
        /// The Administrator's user name.
        user: &'a str,
        /// Its password. Never logged, printed or stored.
        password: &'a str,
        /// The most text to read.
        limit: usize,
    },
    /// Send `line` on the open telnet session; answer with the text up to the next prompt.
    TelnetLine {
        /// The command line.
        line: &'a str,
        /// The most text to read.
        limit: usize,
    },
    /// A new FTP session: log in, binary mode, passive, `RETR path`; answer with the bytes.
    FtpRetrieve {
        /// The user name.
        user: &'a str,
        /// The password.
        password: &'a str,
        /// The file.
        path: &'static str,
        /// The most bytes to read: a longer file is an error.
        limit: usize,
    },
    /// A new FTP session: log in, binary mode, passive, `STOR path` with `data`.
    FtpStore {
        /// The user name.
        user: &'a str,
        /// The password.
        password: &'a str,
        /// The file.
        path: &'static str,
        /// Its content.
        data: &'a [u8],
    },
    /// Send `line`, if there is one, and close the telnet session. Nothing is waited for.
    TelnetClose {
        /// `exit`, when the session is at the shell.
        line: Option<&'static str>,
    },
}

impl Operation {
    pub(crate) fn new(op: Op) -> Self {
        Operation { op }
    }

    pub(crate) fn shell(c: Command) -> Self {
        Operation {
            op: Op::Shell(c, c.line()),
        }
    }

    /// What to do.
    pub fn wire(&self) -> Wire<'_> {
        match &self.op {
            Op::Login(c) => Wire::TelnetLogin {
                user: c.username(),
                password: c.password(),
                limit: TEXT_LIMIT,
            },
            Op::Shell(_, line) => Wire::TelnetLine {
                line,
                limit: TEXT_LIMIT,
            },
            Op::Fetch(f, c) => Wire::FtpRetrieve {
                user: c.username(),
                password: c.password(),
                path: match f {
                    Fetch::MuxSync => MUX_SYNC_PATH,
                    Fetch::Tool => TOOL_PATH,
                },
                // one byte more than the file may have, so a longer one is seen as longer
                limit: match f {
                    Fetch::MuxSync => super::tool::MUX_SYNC_SIZE + 1,
                    Fetch::Tool => super::tool::TOOL.len() + 1,
                },
            },
            Op::Store(data, _, c) => Wire::FtpStore {
                user: c.username(),
                password: c.password(),
                path: TOOL_PATH,
                data,
            },
            Op::Close { logged_in } => Wire::TelnetClose {
                line: logged_in.then_some("exit"),
            },
        }
    }

    /// The operation in words, for a log: the command line or the FTP command. It holds no
    /// password and no file content.
    pub fn describe(&self) -> String {
        match &self.op {
            Op::Login(c) => format!("telnet login as {}", c.username()),
            Op::Shell(_, line) => format!("telnet: {line}"),
            Op::Fetch(Fetch::MuxSync, _) => format!("ftp: RETR {MUX_SYNC_PATH}"),
            Op::Fetch(Fetch::Tool, _) => format!("ftp: RETR {TOOL_PATH}"),
            Op::Store(data, mode, _) => format!(
                "ftp: STOR {TOOL_PATH} ({} bytes, {})",
                data.len(),
                match mode {
                    super::tool::Mode::CheckOnly => "check only",
                    super::tool::Mode::MayWrite => "may write",
                }
            ),
            Op::Close { logged_in: true } => "telnet: exit".into(),
            Op::Close { logged_in: false } => "telnet: close".into(),
        }
    }
}

impl fmt::Debug for Operation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Operation({})", self.describe())
    }
}

/// The answer to an [`Operation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The text a telnet login or line was answered with, as received (telnet's own control
    /// sequences taken out), up to and with the prompt.
    Text(String),
    /// The bytes of a fetched file.
    Bytes(Vec<u8>),
    /// A store or a close that was carried out.
    Done,
}

/// An [`Operation`] that could not be carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkFailure {
    /// The unit did not answer in the operation's time.
    Timeout,
    /// The connection could not be made or broke (the system's error text).
    Connection(String),
    /// The unit sent more than the operation's limit.
    TooLong,
    /// The FTP server answered a step with something else than the expected reply (the step
    /// and the reply's three digits; never the reply's text).
    Ftp {
        /// `USER`, `PASS`, `TYPE`, `PASV`, `RETR`, `STOR` or `greeting`, `transfer`.
        step: &'static str,
        /// The reply code, 0 when there was none.
        code: u16,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every command line there is, spelled out: a new command, or a change to one, has to
    /// be made here too.
    #[test]
    fn the_command_lines_are_these_and_no_others() {
        let pid = Pid::parse("44").unwrap();
        // (a match with no wildcard: a new variant does not compile until it is listed)
        let expected = |c: Command| match c {
            Command::ListTmp => "ls /tmp",
            Command::ProcVersion => "cat /proc/version",
            Command::EtcVersion => "cat /etc/version",
            Command::Ps => "ps",
            Command::Maps(_) => "cat /proc/44/maps",
            Command::MakeToolExecutable => "chmod 755 /tmp/pokeword",
            Command::RunTool => "/tmp/pokeword",
            Command::RunToolWrite => "/tmp/pokeword w",
            Command::RemoveTool => "rm /tmp/pokeword",
        };
        for c in [
            Command::ListTmp,
            Command::ProcVersion,
            Command::EtcVersion,
            Command::Ps,
            Command::Maps(pid),
            Command::MakeToolExecutable,
            Command::RunTool,
            Command::RunToolWrite,
            Command::RemoveTool,
        ] {
            assert_eq!(c.line(), expected(c));
            match Operation::shell(c).wire() {
                Wire::TelnetLine { line, .. } => assert_eq!(line, expected(c)),
                _ => panic!("not a telnet line"),
            }
        }
    }

    /// The only part of a line that comes from the unit is a pid, and a pid is digits.
    #[test]
    fn a_pid_is_one_to_five_digits() {
        for (s, ok) in [
            ("1", true),
            ("44", true),
            ("99999", true),
            ("0", false),
            ("", false),
            ("100000", false),
            ("4 4", false),
            ("44;reboot", false),
            ("-1", false),
            ("+4", false),
            ("4/../x", false),
        ] {
            assert_eq!(Pid::parse(s).is_some(), ok, "{s:?}");
        }
        assert_eq!(
            Command::Maps(Pid::parse("00044").unwrap()).line(),
            "cat /proc/44/maps"
        );
    }

    #[test]
    fn the_ftp_operations_name_two_paths() {
        let c = Credentials::new("Admin", "hunter2").unwrap();
        let fetch = |f| match Operation::new(Op::Fetch(f, c.clone())).wire() {
            Wire::FtpRetrieve { path, limit, .. } => (path, limit),
            _ => panic!("not a fetch"),
        };
        assert_eq!(fetch(Fetch::MuxSync), ("/bin/mux_sync", 114_001));
        assert_eq!(fetch(Fetch::Tool), ("/tmp/pokeword", 845));
        let op = Operation::new(Op::Store(
            vec![1, 2, 3],
            super::super::tool::Mode::CheckOnly,
            c,
        ));
        match op.wire() {
            Wire::FtpStore { path, data, .. } => {
                assert_eq!((path, data), ("/tmp/pokeword", &[1, 2, 3][..]))
            }
            _ => panic!("not a store"),
        }
    }

    #[test]
    fn nothing_printed_holds_the_password() {
        let c = Credentials::new("Admin", "hunter2").unwrap();
        for op in [
            Operation::new(Op::Login(c.clone())),
            Operation::new(Op::Fetch(Fetch::MuxSync, c.clone())),
            Operation::new(Op::Store(
                b"hunter2".to_vec(),
                super::super::tool::Mode::MayWrite,
                c.clone(),
            )),
        ] {
            let text = format!("{op:?} {}", op.describe());
            assert!(!text.contains("hunter2"), "{text}");
        }
        match Operation::new(Op::Login(c)).wire() {
            Wire::TelnetLogin { user, password, .. } => {
                assert_eq!((user, password), ("Admin", "hunter2"))
            }
            _ => panic!("not a login"),
        }
    }
}
