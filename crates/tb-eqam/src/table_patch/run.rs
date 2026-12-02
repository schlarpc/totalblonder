//! One visit to the unit: a telnet session that checks every guard, looks at the instruction,
//! writes it if it is the firmware's and every guard holds, and removes what it uploaded.
//!
//! A [`Run`] is a step machine. [`Run::next_operation`] gives the one [`Operation`] to carry out,
//! [`Run::on_reply`] takes its answer, and when `next` gives none [`Run::finish`] gives the
//! [`Report`]. The run decides everything; the adapter moves bytes.
//!
//! The guards, in the order they act (those of `tools/tablepatch/apply.py`, one made
//! stricter):
//!
//! 1. `/proc/version` and `/etc/version` are those of firmware 1.1.13.
//! 2. `ps` shows exactly one `/bin/mux_sync`; its address map has exactly one region of the
//!    table's size and exactly one other region large enough for the program.
//! 3. `/bin/mux_sync`, fetched over FTP, has the size and SHA-256 of the 1.1.13 binary.
//! 4. The tool is uploaded with a parameter block that cannot write (mode word 0), read back
//!    over FTP and compared before it is made executable.
//! 5. On the unit the tool compares 17 words with what they must be (the program's header,
//!    ten words around the instruction, three of them calls whose encoding depends on the
//!    load address, the instruction that loads the table's size, the allocator's size word
//!    in front of the table) and then the instruction itself, which must be exactly the old
//!    or the new one.
//! 6. Only when that run reports the old instruction is the tool uploaded again with mode
//!    word 1, read back and compared, run once more without its argument (it must report the
//!    same), and then run with the argument `w`. Both switches are needed for the one store.
//!    (`apply.py` uploads the writing image from the start; here a check never puts one on
//!    the unit.)
//! 7. The tool is run again and must report the new instruction.
//! 8. The tool is removed and `/tmp` listed: the file must be gone. This is done on every
//!    path once the file may exist, with one new session for it if the first one broke.
//!
//! A run made with [`Intent::Check`] stops after guard 5: it has no step that uploads a
//! writing image or runs the tool with its argument.

use super::ops::{Command, Fetch, LinkFailure, Op, Operation, Pid, Reply, TOOL_NAME};
use super::tool::{self, Line, Mode, NEW_WORD, NPROBE, OLD_WORD, TableReading, Target};
use crate::types::Credentials;

/// What a run may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    /// Look only: the guards, the instruction, the counters. Nothing is written.
    Check,
    /// Look, and replace the instruction if it is the firmware's.
    Patch,
}

/// A guard that did not hold. Nothing was written, and trying again soon would find the
/// same: the unit is not the one the patch was made for, or is not in the expected state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The telnet login was not accepted.
    Login,
    /// The named file does not hold the version string of firmware 1.1.13.
    Firmware {
        /// `/proc/version` or `/etc/version`.
        file: &'static str,
    },
    /// The address map of `mux_sync` is not the expected one.
    AddressMap {
        /// The regions it has.
        regions: usize,
    },
    /// `/bin/mux_sync` on the unit is not the 1.1.13 binary.
    Binary {
        /// Its size.
        size: usize,
    },
    /// A word that must surround the instruction is not what it must be.
    Context {
        /// Which of the checked words.
        index: u32,
        /// The word found there.
        found: u32,
        /// Its address and the word expected, where `index` names one of the checks.
        expected: Option<(u32, u32)>,
    },
    /// The word at the instruction's address is neither the firmware's nor the patch.
    SiteWord {
        /// The address.
        address: u32,
        /// The word found.
        found: u32,
    },
    /// The tool answered with a state that has no meaning here.
    Tool {
        /// The state letter.
        state: char,
    },
}

/// A run that could not finish for a reason that may pass: tried again, with a growing wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// An operation could not be carried out.
    Link {
        /// The operation, in words.
        during: String,
        /// What happened.
        failure: LinkFailure,
    },
    /// A telnet answer without the shell's prompt, or one that cannot be read.
    Garbled {
        /// The operation.
        during: String,
    },
    /// `ps` does not show exactly one `/bin/mux_sync` (none yet, shortly after a boot).
    Process {
        /// How many it shows.
        found: usize,
    },
    /// The uploaded tool did not read back as it was sent.
    Upload,
    /// The tool printed no line that can be read.
    NoAnswer,
    /// The tool did not report the write as made, or the instruction was not the new one
    /// afterwards.
    Write {
        /// The state it reported.
        state: char,
    },
    /// The server is stopping.
    Stopped,
}

/// What a run found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The instruction is the patched one (found so, or written by this run).
    InPlace,
    /// The instruction is the firmware's and this run was only to look.
    Unpatched,
    /// A guard did not hold.
    Refused(Refusal),
    /// The run could not finish.
    Failed(Failure),
}

/// The one word a run wrote into the unit's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Written {
    /// The address.
    pub site: u32,
    /// The word that was there.
    pub old: u32,
    /// The word written.
    pub new: u32,
}

/// The result of a [`Run`]. Only a run makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    verdict: Verdict,
    wrote: Option<Written>,
    table: Option<TableReading>,
    left_behind: bool,
}

impl Report {
    /// What was found.
    pub fn verdict(&self) -> &Verdict {
        &self.verdict
    }

    /// The word this run wrote, if it wrote. (It can have written and still not end
    /// [`Verdict::InPlace`]: when the check after the write failed.)
    pub fn wrote(&self) -> Option<Written> {
        self.wrote
    }

    /// The table's counters as the tool last read them, when it got that far.
    pub fn table(&self) -> Option<TableReading> {
        self.table
    }

    /// This visit found the patched instruction (it did not write it) and no counter above
    /// what a cleared table holds: the patch is seen doing its work. A visit that wrote
    /// never says so, whatever the counters read: no patched pass has run yet, and a table
    /// that looks cleared then is only a young one.
    pub fn confirms_cleared(&self) -> bool {
        self.verdict == Verdict::InPlace
            && self.wrote.is_none()
            && self.table.is_some_and(|t| t.cleared())
    }

    /// The tool's file may still be in the unit's `/tmp`: it could not be removed, or the
    /// listing afterwards still showed it.
    pub fn left_behind(&self) -> bool {
        self.left_behind
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Login,
    ListBefore,
    ProcVersion,
    EtcVersion,
    Ps,
    Maps,
    FetchMuxSync,
    StoreCheck,
    FetchCheck,
    ChmodCheck,
    RunCheck,
    StoreWrite,
    FetchWrite,
    ChmodWrite,
    RunRecheck,
    RunWrite,
    RunVerify,
    // from here: leaving
    Remove,
    ListAfter,
    Close,
    /// Drop a session that broke, then log in once more to remove the file.
    Hangup,
    Relogin,
    Done,
}

impl Step {
    fn leaving(self) -> bool {
        matches!(
            self,
            Step::Remove
                | Step::ListAfter
                | Step::Close
                | Step::Hangup
                | Step::Relogin
                | Step::Done
        )
    }
}

/// One visit to the unit.
#[derive(Debug)]
pub struct Run {
    credentials: Credentials,
    intent: Intent,
    step: Step,
    awaiting: Option<String>,
    stop: bool,
    logged_in: bool,
    /// The tool's file may be in `/tmp`: it was listed there, or a store was started.
    may_be_present: bool,
    reconnected: bool,
    pid: Option<Pid>,
    target: Option<Target>,
    /// The image last stored.
    image: Vec<u8>,
    verdict: Option<Verdict>,
    wrote: Option<Written>,
    table: Option<TableReading>,
    left_behind: bool,
}

/// What a tool line says about the instruction.
enum Seen {
    Old(TableReading),
    New(TableReading),
    Refuse(Refusal),
}

impl Run {
    /// A run as the Administrator account `credentials` (the unit's telnet and FTP take the
    /// web interface's Administrator login).
    pub fn new(credentials: Credentials, intent: Intent) -> Self {
        Run {
            credentials,
            intent,
            step: Step::Login,
            awaiting: None,
            stop: false,
            logged_in: false,
            may_be_present: false,
            reconnected: false,
            pid: None,
            target: None,
            image: Vec::new(),
            verdict: None,
            wrote: None,
            table: None,
            left_behind: false,
        }
    }

    /// The next operation to carry out, or `None` when the run is over (or the answer to the
    /// last one has not been given).
    pub fn next_operation(&mut self) -> Option<Operation> {
        if self.awaiting.is_some() {
            return None;
        }
        let creds = || self.credentials.clone();
        let op = match self.step {
            Step::Login | Step::Relogin => Operation::new(Op::Login(creds())),
            Step::ListBefore | Step::ListAfter => Operation::shell(Command::ListTmp),
            Step::ProcVersion => Operation::shell(Command::ProcVersion),
            Step::EtcVersion => Operation::shell(Command::EtcVersion),
            Step::Ps => Operation::shell(Command::Ps),
            Step::Maps => match self.pid {
                Some(pid) => Operation::shell(Command::Maps(pid)),
                None => return self.lost_my_place(),
            },
            Step::FetchMuxSync => Operation::new(Op::Fetch(Fetch::MuxSync, creds())),
            Step::StoreCheck | Step::StoreWrite => {
                let mode = if self.step == Step::StoreWrite && self.intent == Intent::Patch {
                    Mode::MayWrite
                } else {
                    Mode::CheckOnly
                };
                let Some(t) = &self.target else {
                    return self.lost_my_place();
                };
                self.image = t.image(mode);
                self.may_be_present = true;
                Operation::new(Op::Store(self.image.clone(), mode, creds()))
            }
            Step::FetchCheck | Step::FetchWrite => Operation::new(Op::Fetch(Fetch::Tool, creds())),
            Step::ChmodCheck | Step::ChmodWrite => Operation::shell(Command::MakeToolExecutable),
            Step::RunCheck | Step::RunRecheck | Step::RunVerify => {
                Operation::shell(Command::RunTool)
            }
            // (the one place the writing command is made: after a recheck that saw the old
            // instruction, in a run that may patch)
            Step::RunWrite if self.intent == Intent::Patch => {
                Operation::shell(Command::RunToolWrite)
            }
            Step::RunWrite => return self.lost_my_place(),
            Step::Remove => Operation::shell(Command::RemoveTool),
            Step::Close => Operation::new(Op::Close {
                logged_in: self.logged_in,
            }),
            Step::Hangup => Operation::new(Op::Close { logged_in: false }),
            Step::Done => return None,
        };
        self.awaiting = Some(op.describe());
        Some(op)
    }

    /// A step without what it needs: a fault of this machine, not of the unit. The run ends
    /// through its cleanup.
    fn lost_my_place(&mut self) -> Option<Operation> {
        self.settle(Verdict::Failed(Failure::Garbled {
            during: format!("{:?}", self.step),
        }));
        self.leave();
        self.next_operation()
    }

    /// The server is stopping: the run goes to its cleanup (the file removed, the session
    /// closed) and ends.
    pub fn abort(&mut self) {
        self.stop = true;
        if self.awaiting.is_none() {
            self.stop_now();
        }
    }

    fn stop_now(&mut self) {
        if self.step.leaving() {
            return;
        }
        self.settle(Verdict::Failed(Failure::Stopped));
        if self.step == Step::Login {
            self.step = Step::Done;
        } else {
            self.leave();
        }
    }

    /// The result, once [`Run::next_operation`] gives no operation.
    pub fn finish(self) -> Report {
        Report {
            verdict: self.verdict.unwrap_or(Verdict::Failed(Failure::Stopped)),
            wrote: self.wrote,
            table: self.table,
            left_behind: self.left_behind,
        }
    }

    fn settle(&mut self, v: Verdict) {
        if self.verdict.is_none() {
            self.verdict = Some(v);
        }
    }

    /// Leave on the open session: remove the file if it may be there, then close.
    fn leave(&mut self) {
        self.step = if self.may_be_present {
            Step::Remove
        } else {
            Step::Close
        };
    }

    /// The telnet session cannot be used any more. If the file may be on the unit, one new
    /// session is made to remove it.
    fn session_lost(&mut self) {
        self.logged_in = false;
        if self.may_be_present && !self.reconnected {
            self.reconnected = true;
            self.step = Step::Hangup;
        } else {
            self.left_behind = self.may_be_present;
            self.step = Step::Close;
        }
    }

    /// The answer to the operation [`Run::next_operation`] gave.
    pub fn on_reply(&mut self, reply: Result<Reply, LinkFailure>) {
        let Some(during) = self.awaiting.take() else {
            return;
        };
        self.step_on(during, reply);
        if self.stop {
            self.stop_now();
        }
    }

    /// The body of a telnet answer, or the session is lost.
    fn body(
        &mut self,
        during: &str,
        command: Command,
        reply: Result<Reply, LinkFailure>,
    ) -> Option<String> {
        let failure = match reply {
            Ok(Reply::Text(raw)) => match clean(&command.line(), &raw) {
                Some(body) => return Some(body),
                None => Failure::Garbled {
                    during: during.to_owned(),
                },
            },
            Ok(_) => Failure::Garbled {
                during: during.to_owned(),
            },
            Err(failure) => Failure::Link {
                during: during.to_owned(),
                failure,
            },
        };
        self.settle(Verdict::Failed(failure));
        self.session_lost();
        None
    }

    /// The bytes of an FTP fetch, or the run leaves (the telnet session is still good).
    fn bytes(&mut self, during: &str, reply: Result<Reply, LinkFailure>) -> Option<Vec<u8>> {
        let failure = match reply {
            Ok(Reply::Bytes(b)) => return Some(b),
            Ok(_) => Failure::Garbled {
                during: during.to_owned(),
            },
            Err(failure) => Failure::Link {
                during: during.to_owned(),
                failure,
            },
        };
        self.settle(Verdict::Failed(failure));
        self.leave();
        None
    }

    fn refuse(&mut self, r: Refusal) {
        self.settle(Verdict::Refused(r));
        self.leave();
    }

    fn fail(&mut self, f: Failure) {
        self.settle(Verdict::Failed(f));
        self.leave();
    }

    /// What the tool's answer says about the instruction: the old one, the new one, or a
    /// refusal. `None`: no line that can be read (the run has left).
    fn seen(&mut self, body: &str) -> Option<Seen> {
        let (Some(line), Some(t)) = (tool::parse_line(body), &self.target) else {
            self.fail(Failure::NoAnswer);
            return None;
        };
        let Line {
            state,
            site_word,
            aux,
            probes,
        } = line;
        let full = probes.len() == NPROBE;
        Some(match state {
            'O' if site_word == OLD_WORD && full => Seen::Old(t.reading(&probes)),
            'A' if site_word == NEW_WORD && full => Seen::New(t.reading(&probes)),
            'C' => Seen::Refuse(Refusal::Context {
                index: aux,
                found: site_word,
                expected: t.checks.get(aux as usize).copied(),
            }),
            'X' => Seen::Refuse(Refusal::SiteWord {
                address: t.site,
                found: site_word,
            }),
            state => Seen::Refuse(Refusal::Tool { state }),
        })
    }

    fn step_on(&mut self, during: String, reply: Result<Reply, LinkFailure>) {
        let during = during.as_str();
        match self.step {
            Step::Login => match reply {
                Ok(Reply::Text(t)) if ends_with_prompt(&t) => {
                    self.logged_in = true;
                    self.step = Step::ListBefore;
                }
                Ok(Reply::Text(t)) if login_refused(&t) => {
                    self.settle(Verdict::Refused(Refusal::Login));
                    self.step = Step::Close;
                }
                Ok(_) => {
                    self.settle(Verdict::Failed(Failure::Garbled {
                        during: during.to_owned(),
                    }));
                    self.step = Step::Close;
                }
                Err(failure) => {
                    self.settle(Verdict::Failed(Failure::Link {
                        during: during.to_owned(),
                        failure,
                    }));
                    self.step = Step::Close;
                }
            },
            Step::ListBefore => {
                if let Some(b) = self.body(during, Command::ListTmp, reply) {
                    self.may_be_present = listed(&b);
                    self.step = Step::ProcVersion;
                }
            }
            Step::ProcVersion => {
                if let Some(b) = self.body(during, Command::ProcVersion, reply) {
                    if one_spaced(&b).contains(tool::PROC_VERSION) {
                        self.step = Step::EtcVersion;
                    } else {
                        self.refuse(Refusal::Firmware {
                            file: "/proc/version",
                        });
                    }
                }
            }
            Step::EtcVersion => {
                if let Some(b) = self.body(during, Command::EtcVersion, reply) {
                    if one_spaced(&b).contains(tool::ETC_VERSION) {
                        self.step = Step::Ps;
                    } else {
                        self.refuse(Refusal::Firmware {
                            file: "/etc/version",
                        });
                    }
                }
            }
            Step::Ps => {
                if let Some(b) = self.body(during, Command::Ps, reply) {
                    let found = mux_sync_pids(&b);
                    match found.as_slice() {
                        [Some(pid)] => {
                            self.pid = Some(*pid);
                            self.step = Step::Maps;
                        }
                        _ => self.fail(Failure::Process { found: found.len() }),
                    }
                }
            }
            Step::Maps => {
                let Some(pid) = self.pid else {
                    return self.leave();
                };
                if let Some(b) = self.body(during, Command::Maps(pid), reply) {
                    let regions = regions(&b);
                    match regions.as_deref().and_then(Target::of) {
                        Some(t) => {
                            self.target = Some(t);
                            self.step = Step::FetchMuxSync;
                        }
                        None => self.refuse(Refusal::AddressMap {
                            regions: regions.map_or(MAX_REGIONS + 1, |r| r.len()),
                        }),
                    }
                }
            }
            Step::FetchMuxSync => {
                if let Some(b) = self.bytes(during, reply) {
                    if tool::is_mux_sync(&b) {
                        self.step = Step::StoreCheck;
                    } else {
                        self.refuse(Refusal::Binary { size: b.len() });
                    }
                }
            }
            Step::StoreCheck | Step::StoreWrite => match reply {
                Ok(Reply::Done) => {
                    self.step = if self.step == Step::StoreCheck {
                        Step::FetchCheck
                    } else {
                        Step::FetchWrite
                    };
                }
                Ok(_) => self.fail(Failure::Garbled {
                    during: during.to_owned(),
                }),
                Err(failure) => self.fail(Failure::Link {
                    during: during.to_owned(),
                    failure,
                }),
            },
            Step::FetchCheck | Step::FetchWrite => {
                if let Some(b) = self.bytes(during, reply) {
                    if b == self.image {
                        self.step = if self.step == Step::FetchCheck {
                            Step::ChmodCheck
                        } else {
                            Step::ChmodWrite
                        };
                    } else {
                        self.fail(Failure::Upload);
                    }
                }
            }
            Step::ChmodCheck | Step::ChmodWrite => {
                if self
                    .body(during, Command::MakeToolExecutable, reply)
                    .is_some()
                {
                    self.step = if self.step == Step::ChmodCheck {
                        Step::RunCheck
                    } else {
                        Step::RunRecheck
                    };
                }
            }
            Step::RunCheck | Step::RunRecheck => {
                let Some(b) = self.body(during, Command::RunTool, reply) else {
                    return;
                };
                match self.seen(&b) {
                    None => {}
                    Some(Seen::Refuse(r)) => self.refuse(r),
                    Some(Seen::New(reading)) => {
                        self.table = Some(reading);
                        self.settle(Verdict::InPlace);
                        self.leave();
                    }
                    Some(Seen::Old(reading)) => {
                        self.table = Some(reading);
                        match (self.intent, self.step) {
                            (Intent::Check, _) => {
                                self.settle(Verdict::Unpatched);
                                self.leave();
                            }
                            (Intent::Patch, Step::RunCheck) => self.step = Step::StoreWrite,
                            (Intent::Patch, _) => self.step = Step::RunWrite,
                        }
                    }
                }
            }
            Step::RunWrite => {
                let Some(b) = self.body(during, Command::RunToolWrite, reply) else {
                    return;
                };
                let (line, site) = (tool::parse_line(&b), self.target.as_ref().map(|t| t.site));
                match (line, site) {
                    (Some(l), Some(site))
                        if l.state == 'W' && l.aux == OLD_WORD && l.site_word == NEW_WORD =>
                    {
                        self.wrote = Some(Written {
                            site,
                            old: OLD_WORD,
                            new: NEW_WORD,
                        });
                        self.step = Step::RunVerify;
                    }
                    (Some(l), _) => self.fail(Failure::Write { state: l.state }),
                    (None, _) => self.fail(Failure::NoAnswer),
                }
            }
            Step::RunVerify => {
                let Some(b) = self.body(during, Command::RunTool, reply) else {
                    return;
                };
                match self.seen(&b) {
                    None => {}
                    Some(Seen::New(reading)) => {
                        self.table = Some(reading);
                        self.settle(Verdict::InPlace);
                        self.leave();
                    }
                    Some(Seen::Old(_)) => self.fail(Failure::Write { state: 'O' }),
                    Some(Seen::Refuse(r)) => self.refuse(r),
                }
            }
            Step::Remove => {
                // (what `rm` printed does not matter: the listing decides)
                if self.body(during, Command::RemoveTool, reply).is_some() {
                    self.step = Step::ListAfter;
                }
            }
            Step::ListAfter => {
                if let Some(b) = self.body(during, Command::ListTmp, reply) {
                    self.left_behind = listed(&b);
                    self.may_be_present = self.left_behind;
                    self.step = Step::Close;
                }
            }
            Step::Close => self.step = Step::Done,
            Step::Hangup => self.step = Step::Relogin,
            Step::Relogin => match reply {
                Ok(Reply::Text(t)) if ends_with_prompt(&t) => {
                    self.logged_in = true;
                    self.step = Step::Remove;
                }
                _ => {
                    self.left_behind = true;
                    self.step = Step::Close;
                }
            },
            Step::Done => {}
        }
    }
}

/// The most regions a map is read for: `mux_sync` has four.
const MAX_REGIONS: usize = 64;

/// The text ends with the shell's prompt (`/> `).
fn ends_with_prompt(text: &str) -> bool {
    text.trim_end_matches([' ', '\r', '\n']).ends_with('>')
}

/// The login was answered with a refusal, or with the login prompt again.
fn login_refused(text: &str) -> bool {
    text.contains("Login incorrect") || text.trim_end().ends_with("login:")
}

/// A command's output without its echo and the prompt that follows; `None` when the prompt
/// is not there (the answer is not whole).
fn clean(line: &str, raw: &str) -> Option<String> {
    let text = raw.replace('\r', "");
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last()?.trim_end().ends_with('>') {
        lines.pop();
    } else {
        return None;
    }
    if lines.first().is_some_and(|l| l.contains(line)) {
        lines.remove(0);
    }
    Some(lines.join("\n"))
}

/// The text with every run of white space as one space.
fn one_spaced(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether a listing of `/tmp` names the tool's file.
fn listed(body: &str) -> bool {
    body.split_whitespace().any(|n| n == TOOL_NAME)
}

/// The pids of the `/bin/mux_sync` lines of `ps` (`None`: a pid that is not one).
fn mux_sync_pids(body: &str) -> Vec<Option<Pid>> {
    body.lines()
        .filter_map(|l| {
            let mut words = l.split_whitespace();
            let first = words.next()?;
            let last = words.next_back()?;
            (last == "/bin/mux_sync" && first.bytes().all(|b| b.is_ascii_digit()))
                .then(|| Pid::parse(first))
        })
        .collect()
}

/// The regions of a `/proc/<pid>/maps` listing: lines that begin `xxxxxxxx-xxxxxxxx `.
/// `None` when there are more than a process of this unit can have.
fn regions(body: &str) -> Option<Vec<(u32, u32)>> {
    let hex8 = |s: &str| {
        (s.len() == 8 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
            .then(|| u32::from_str_radix(s, 16).ok())
            .flatten()
    };
    let v: Vec<(u32, u32)> = body
        .lines()
        .filter_map(|l| {
            let range = l.split_whitespace().next().filter(|r| l.starts_with(r))?;
            let (a, b) = range.split_once('-')?;
            (l.len() > range.len()).then_some(())?;
            Some((hex8(a)?, hex8(b)?))
        })
        .collect();
    (v.len() <= MAX_REGIONS).then_some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_answer_is_its_body_between_echo_and_prompt() {
        assert_eq!(
            clean("ls /tmp", "ls /tmp\r\nconfig_file.dat\r\nsyslog.dat\r\n/> ").as_deref(),
            Some("config_file.dat\nsyslog.dat")
        );
        assert_eq!(
            clean("chmod 755 /tmp/pokeword", "chmod 755 /tmp/pokeword\r\n/> ").as_deref(),
            Some("")
        );
        // no echo: the body is whole
        assert_eq!(clean("ps", "a\r\n/> ").as_deref(), Some("a"));
        // no prompt: not an answer
        assert_eq!(clean("ps", "ps\r\n  PID PORT"), None);
        assert_eq!(clean("ps", ""), None);
        assert!(ends_with_prompt(
            "Sash command shell (version 1.1.1)\r\n/> "
        ));
        assert!(!ends_with_prompt("\r\nLogin incorrect\r\nuClinux login: "));
        assert!(login_refused("\r\nLogin incorrect\r\n"));
        assert!(login_refused("\r\nuClinux login: "));
        assert!(!login_refused("Blonder Tongue Laboratories, Inc.\r\n"));
    }

    /// `ps` as the unit prints it (`work/device/telnet/session1.txt`).
    #[test]
    fn the_mux_sync_lines_of_ps() {
        let ps = "  PID PORT STAT  SIZE SHARED %CPU COMMAND\n    1      S     147K     0K  0.0 /init\n   44      S     535K     0K  0.0 /bin/mux_sync\n   45      S     258K     0K  0.0 /bin/web_command_monitor\n  205   p0 R     147K     0K  7.3 -sh";
        assert_eq!(mux_sync_pids(ps), [Pid::parse("44")]);
        assert_eq!(mux_sync_pids(&ps.replace("mux_sync", "other")), []);
        let two = format!("{ps}\n  300      S     535K     0K  0.0 /bin/mux_sync");
        assert_eq!(mux_sync_pids(&two).len(), 2);
        // a line that only names it, a pid that is not one
        assert_eq!(mux_sync_pids("/bin/mux_sync"), []);
        assert_eq!(mux_sync_pids("x S /bin/mux_sync"), []);
        assert_eq!(mux_sync_pids("44 S cat /bin/mux_sync x"), []);
        assert_eq!(mux_sync_pids("1234567 S /bin/mux_sync"), [None]);
    }

    #[test]
    fn the_regions_of_a_map() {
        let maps = "003c0000-003e5000 rw-p 00000000 00:00 0\n005f5000-005f6000 rw-p 00000000 00:00 0\n00ec0000-00f00000 rwxp 00000000 00:00 0\n";
        assert_eq!(
            regions(maps).unwrap(),
            [
                (0x3c_0000, 0x3e_5000),
                (0x5f_5000, 0x5f_6000),
                (0xec_0000, 0xf0_0000)
            ]
        );
        for bad in [
            "cat: /proc/44/maps: No such file or directory",
            "003c0000-003e5000",
            "003C0000-003E5000 rw-p",
            "03c0000-003e5000 rw-p",
            " 003c0000-003e5000 rw-p",
            "003c0000 003e5000 rw-p",
        ] {
            assert_eq!(regions(bad).unwrap(), [], "{bad:?}");
        }
        let many = "00000000-00001000 rw-p\n".repeat(MAX_REGIONS + 1);
        assert_eq!(regions(&many), None);
    }
}
