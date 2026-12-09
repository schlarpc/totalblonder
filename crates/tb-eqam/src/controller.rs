//! The supervisor, the client and the program-table patcher wired together: the whole sans-io
//! device controller.

use std::time::Duration;

use crate::client::{Client, ClientConfig, Next};
use crate::plan::DesiredState;
use crate::request::{Response, TransportFailure};
use crate::supervisor::{Action, Alarm, AlarmKey, Supervisor, SupervisorConfig};
use crate::table_patch::{Intent, PatchConfig, PatchEvent, Patcher, Report, Run};
use crate::types::{Accounts, Credentials};

/// What the adapter should do, and what the operator should hear about.
#[derive(Debug)]
pub struct Step<'a> {
    /// Send, wait or idle.
    pub next: Next<'a>,
    /// Alarms, clears, write logs and rate-limit notes (jobs are handled internally).
    pub actions: Vec<Action>,
}

/// Supervisor, client and patcher.
#[derive(Debug)]
pub struct Controller {
    client: Client,
    supervisor: Supervisor,
    patcher: Patcher,
    /// The Administrator account, for the patcher's telnet and FTP (the polls may be a
    /// read-only account's).
    admin: Credentials,
    /// The supervisor's count of boots, as last passed to the patcher.
    boots: u64,
}

impl Controller {
    /// A controller starting at `now`: it polls with `accounts`' read-only account where
    /// there is one, else with its Administrator, and writes as the Administrator.
    pub fn new(
        accounts: Accounts,
        client: ClientConfig,
        supervisor: SupervisorConfig,
        desired: DesiredState,
        now: Duration,
    ) -> Self {
        let off = PatchConfig {
            enabled: false,
            ..PatchConfig::default()
        };
        let mut supervisor = Supervisor::new(supervisor, desired, now);
        supervisor.set_read_only_polls(accounts.polls_read_only());
        Controller {
            admin: accounts.admin.clone(),
            client: Client::new(accounts, client),
            supervisor,
            patcher: Patcher::new(off, now),
            boots: 0,
        }
    }

    /// The same controller, keeping the program-table patch in the unit as `config` says
    /// (SPEC §10.4), with the Administrator account for telnet and FTP. This does not depend
    /// on the supervisor's mode: `report` governs the web forms only.
    pub fn with_table_patch(mut self, config: PatchConfig, now: Duration) -> Self {
        self.patcher = Patcher::new(config, now);
        self.refresh_patch(now);
        self
    }

    /// New settings of the patch (a reload).
    pub fn set_table_patch(&mut self, config: PatchConfig, now: Duration) -> Vec<Action> {
        let events = self.patcher.set_config(config, now);
        let out = self.patch_events(now, events);
        self.refresh_patch(now);
        out
    }

    /// The patcher (its settings and schedule).
    pub fn table_patch(&self) -> &Patcher {
        &self.patcher
    }

    /// A visit to the unit that is due at `now`: carry out its operations, then give its
    /// report to [`Controller::table_patch_finished`]. `None` while none is due: the patch is
    /// off, the unit is not reached or has just booted, the supervisor is paused, or the
    /// last visit's result says to wait.
    pub fn table_patch_run(&mut self, now: Duration) -> Option<Run> {
        self.refresh_patch(now);
        if !self.patcher.due(now, self.supervisor.unit_uptime(now)) {
            return None;
        }
        self.patcher.begin();
        Some(Run::new(self.admin.clone(), Intent::Patch))
    }

    /// The report of the visit [`Controller::table_patch_run`] gave.
    pub fn table_patch_finished(&mut self, now: Duration, report: &Report) -> Vec<Action> {
        // (a boot seen while the visit ran reaches the patcher first)
        self.refresh_patch(now);
        let events = self.patcher.finished(now, report);
        let out = self.patch_events(now, events);
        self.refresh_patch(now);
        out
    }

    fn patch_events(&mut self, now: Duration, events: Vec<PatchEvent>) -> Vec<Action> {
        let mut out = Vec::new();
        for e in events {
            match e {
                PatchEvent::Written { wrote, table } => {
                    out.push(Action::TablePatchWritten { wrote, table })
                }
                PatchEvent::TableCleared => self.supervisor.note_table_cleared(now),
                PatchEvent::Trouble(t) => out.extend(
                    self.supervisor
                        .raise_anew(AlarmKey::TablePatchTrouble, Alarm::TablePatchTrouble(t)),
                ),
                PatchEvent::TroubleOver => {
                    out.extend(self.supervisor.clear(AlarmKey::TablePatchTrouble))
                }
            }
        }
        out
    }

    /// Passes a boot the supervisor has seen on to the patcher, and the patcher's metrics to
    /// the supervisor's.
    fn refresh_patch(&mut self, now: Duration) {
        let boots = self.supervisor.boots_seen();
        if boots != self.boots {
            self.boots = boots;
            self.patcher.unit_rebooted(now);
        }
        self.supervisor
            .set_table_patch_metrics(self.patcher.metrics(now));
    }

    fn absorb(&mut self, actions: Vec<Action>) -> Vec<Action> {
        let mut out = Vec::new();
        for a in actions {
            match a {
                Action::Job(j) => self.client.submit(j),
                other => out.push(other),
            }
        }
        out
    }

    /// What to do at `now`.
    pub fn next(&mut self, now: Duration) -> Step<'_> {
        let ticked = self.supervisor.tick(now);
        let mut actions = self.absorb(ticked);
        if self.supervisor.paused(now) {
            // A pause holds the writes and the Administrator's logins: those queued and not
            // started are taken back.
            let back = self.client.withdraw_admin_jobs();
            if !back.is_empty() {
                actions.extend(self.supervisor.withdrawn(back));
            }
        }
        for ev in self.client.drain_events() {
            let a = self.supervisor.on_event(now, ev);
            actions.extend(self.absorb(a));
        }
        self.refresh_patch(now);
        let due = self.supervisor.next_due();
        let next = match self.client.next(now) {
            Next::Idle => match due {
                Some(t) => Next::WaitUntil(t.max(now)),
                None => Next::Idle,
            },
            Next::WaitUntil(t) => Next::WaitUntil(due.map_or(t, |d| d.min(t)).max(now)),
            other => other,
        };
        Step { next, actions }
    }

    /// Feed the response to the request [`Controller::next`] handed out.
    pub fn on_response(
        &mut self,
        now: Duration,
        result: Result<Response, TransportFailure>,
    ) -> Vec<Action> {
        let mut out = Vec::new();
        for ev in self.client.on_response(now, result) {
            let a = self.supervisor.on_event(now, ev);
            out.extend(self.absorb(a));
        }
        self.refresh_patch(now);
        out
    }

    /// Gives the device sessions up at `now`, when the adapter stops: the logout requests to
    /// send, one per session held ([`Client::end`]).
    pub fn end(&mut self, now: Duration) -> Vec<crate::refusal::Request> {
        self.client.end(now)
    }

    /// The client (refusal counts, session).
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// The supervisor (metrics, drift, halt). Its metrics hold the patcher's as of the last
    /// call that took the time.
    pub fn supervisor(&self) -> &Supervisor {
        &self.supervisor
    }

    /// The supervisor, for pause / resume / compare-now / reload.
    pub fn supervisor_mut(&mut self) -> &mut Supervisor {
        &mut self.supervisor
    }
}
