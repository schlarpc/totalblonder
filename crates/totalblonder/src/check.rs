//! `--check --env`: what a valid configuration needs of the host it is to run on. The
//! configuration itself is checked by [`crate::config::load`], which depends on nothing but
//! the file; everything here does: files that must be readable, addresses that must be this
//! host's, interfaces with the queueing discipline kernel pacing needs, the worker binaries,
//! ports that must be free, the GPU's device nodes, and the state file.
//!
//! Nothing is started and nothing is sent: sockets are bound and dropped.

use std::net::{SocketAddr, TcpListener, UdpSocket};
use std::path::Path;

use crate::config::{CodecPlan, Destination, InputPlan, Plant, VideoDevice};

/// One thing looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// It is as the configuration needs.
    pub ok: bool,
    /// What was looked at, and what was found.
    pub what: String,
}

impl Finding {
    fn ok(what: impl Into<String>) -> Self {
        Finding {
            ok: true,
            what: what.into(),
        }
    }
    fn fail(what: impl Into<String>) -> Self {
        Finding {
            ok: false,
            what: what.into(),
        }
    }
}

/// A file the server reads: it must exist and be readable.
fn readable(what: &str, path: &Path) -> Finding {
    match std::fs::File::open(path) {
        Ok(_) => Finding::ok(format!("{what} {}: readable", path.display())),
        Err(e) => Finding::fail(format!("{what} {}: {e}", path.display())),
    }
}

/// A file the server writes: its directory must exist and be writable.
fn writable_dir(what: &str, path: &Path) -> Finding {
    let dir = match path.parent() {
        Some(d) if !d.as_os_str().is_empty() => d,
        _ => Path::new("."),
    };
    let probe = dir.join(format!(".totalblonder-check-{}", std::process::id()));
    match std::fs::File::create(&probe) {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            Finding::ok(format!(
                "{what} {}: its directory is writable",
                path.display()
            ))
        }
        Err(e) => Finding::fail(format!(
            "{what} {}: cannot write in {}: {e}",
            path.display(),
            dir.display()
        )),
    }
}

/// A local address: binding a socket to it works only where an interface has it.
fn local_address(what: &str, addr: std::net::Ipv4Addr) -> Finding {
    match UdpSocket::bind((addr, 0)) {
        Ok(_) => Finding::ok(format!("{what} {addr}: an address of this host")),
        Err(e) => Finding::fail(format!("{what} {addr}: not an address of this host ({e})")),
    }
}

/// A port the server listens on: free now.
fn free(what: &str, addr: SocketAddr, tcp: bool) -> Finding {
    let r = if tcp {
        TcpListener::bind(addr).map(drop)
    } else {
        UdpSocket::bind(addr).map(drop)
    };
    let proto = if tcp { "TCP" } else { "UDP" };
    match r {
        Ok(()) => Finding::ok(format!("{what} {proto} {addr}: free")),
        Err(e) => Finding::fail(format!(
            "{what} {proto} {addr}: {e} (is another server, or this one, running?)"
        )),
    }
}

/// A port that must be free, unless this server holds it already (`held`).
fn free_or_held(what: &str, addr: SocketAddr, tcp: bool, held: &[SocketAddr]) -> Finding {
    if held.contains(&addr) {
        Finding::ok(format!("{what} {addr}: held by this server"))
    } else {
        free(what, addr, tcp)
    }
}

/// The tasks (threads and processes) a plan needs of its control group, counted as the
/// NixOS module counted them before the lineup became the control API's (SPEC §13.5.4): the
/// server's four, one per carrier and per interface, two per input a program uses (its socket
/// and its decoder), each decoder worker's limit (64 decoding on the GPU, 8 in software) for
/// each group of `inputs_per_worker` inputs and for the workers made ahead and the one being
/// made, 16 per H.264 program (its encoder worker), the HTTP server's runtime
/// ([`crate::http::THREADS`]: its workers and the most threads its handlers take, whatever the
/// listeners and the viewers, SPEC §13.1), and 128 for the GPU driver and telemetry.
pub fn tasks_needed(plant: &Plant) -> u64 {
    let programs = || plant.carriers.iter().flat_map(|c| &c.programs);
    let users: u64 = programs()
        .map(|p| u64::from(p.live.is_some()) + u64::from(p.standby.is_some()))
        .sum();
    let per = u64::from(plant.inputs_per_worker.max(1));
    let ready = if per > 1 {
        0
    } else {
        u64::from(plant.ready_workers)
    };
    let workers = users.div_ceil(per) + ready + 1;
    let worker_tasks = match plant.decode {
        crate::config::DecodePlan::Host => 8,
        crate::config::DecodePlan::Device { .. } => 64,
    };
    let h264 = programs().filter(|p| p.codec != CodecPlan::Mpeg2).count() as u64;
    4 + plant.carriers.len() as u64
        + plant.output.interfaces.len() as u64
        + 2 * users
        + workers * worker_tasks
        + 16 * h264
        + crate::http::THREADS
        + 128
}

/// The task limit of this process's control group (`pids.max`, systemd's `TasksMax=`), if
/// it has one.
pub fn tasks_max() -> Option<u64> {
    let cg = std::fs::read_to_string("/proc/self/cgroup").ok()?;
    let rel = cg.lines().find_map(|l| l.strip_prefix("0::"))?;
    let max = std::fs::read_to_string(format!("/sys/fs/cgroup{rel}/pids.max")).ok()?;
    max.trim().parse().ok()
}

/// The highest `SCHED_FIFO` priority the server's threads ask for (`runtime::RT_PACER`).
const RT_WANTED: u64 = 40;

/// Whether the threads that keep the stream's time may have real-time scheduling, from
/// `/proc/self/limits` and `/proc/self/status`: `RLIMIT_RTPRIO` of at least [`RT_WANTED`], or
/// `CAP_SYS_NICE`. Without it they run all the same, and wake late when the decoders load the
/// machine: datagrams skipped late, gaps on the wire (the second walkthrough's run outside
/// systemd). A note, never a failure: the NixOS unit sets `LimitRTPRIO`; elsewhere it is the
/// operator's to give.
fn realtime(limits: Option<&str>, status: Option<&str>) -> Finding {
    let rtprio = limits.and_then(|l| {
        l.lines()
            .find_map(|x| x.strip_prefix("Max realtime priority"))
            .and_then(|x| x.split_whitespace().next())
            .map(|x| {
                if x == "unlimited" {
                    u64::MAX
                } else {
                    x.parse().unwrap_or(0)
                }
            })
    });
    // (CAP_SYS_NICE is bit 23)
    let nice = status.is_some_and(|s| {
        s.lines()
            .find_map(|x| x.strip_prefix("CapEff:"))
            .and_then(|x| u64::from_str_radix(x.trim(), 16).ok())
            .is_some_and(|c| c & (1 << 23) != 0)
    });
    match rtprio {
        _ if nice => Finding::ok("real-time scheduling: allowed (CAP_SYS_NICE)"),
        Some(n) if n >= RT_WANTED => {
            Finding::ok(format!("real-time scheduling: allowed (RLIMIT_RTPRIO {n})"))
        }
        Some(n) => Finding::ok(format!(
            "real-time scheduling: not allowed (RLIMIT_RTPRIO {n}; it needs {RT_WANTED}): the \
             threads that keep the stream's time run all the same, and wake late when the \
             decoders load the machine (gaps on the wire). systemd: LimitRTPRIO=50; a shell: \
             ulimit -r 50 where the hard limit allows it (limits.conf rtprio)"
        )),
        None => Finding::ok("real-time scheduling: not known (no /proc/self/limits)"),
    }
}

/// Whether the plan's tasks fit this control group's limit ([`tasks_max`]).
pub fn tasks_here(plant: &Plant) -> Finding {
    tasks(plant, tasks_max())
}

/// Whether the plan's tasks fit `limit` (`None`: no limit known).
fn tasks(plant: &Plant, limit: Option<u64>) -> Finding {
    let need = tasks_needed(plant);
    match limit {
        Some(max) if need > max => Finding::fail(format!(
            "tasks: the plan needs about {need}, this control group allows {max} (systemd's \
             TasksMax; on NixOS services.totalblonder.tasksMax): fewer programs or inputs, or \
             a higher limit"
        )),
        Some(max) => Finding::ok(format!(
            "tasks: about {need} of the {max} this control group allows"
        )),
        None => Finding::ok(format!(
            "tasks: about {need}; no limit on this control group"
        )),
    }
}

/// Everything [`Plant`] needs of this host.
pub fn environment(plant: &Plant) -> Vec<Finding> {
    environment_with(plant, &[])
}

/// What [`environment`] checks, for a reload of a server (SPEC §13.4): the ports that any
/// plan of `running` listens on are this server's own, not taken by another. `running` holds
/// the plan that runs now and, for a step of a reload in steps, the plan the step before
/// leaves: a port the server holds now is its own at every step, though a step in between
/// lets it go (an input that no program uses there).
pub fn environment_while_running(plant: &Plant, running: &[&Plant]) -> Vec<Finding> {
    let mut held: Vec<SocketAddr> = Vec::new();
    for r in running {
        // (the inputs a program uses: only those run, and hold their ports)
        let used = |id: &str| {
            r.carriers
                .iter()
                .flat_map(|c| &c.programs)
                .any(|p| p.live.as_deref() == Some(id) || p.standby.as_deref() == Some(id))
        };
        held.extend(
            r.inputs
                .iter()
                .filter(|i| used(i.id()))
                .filter_map(|i| match i {
                    InputPlan::Rtmp { bind, .. }
                    | InputPlan::TsUdp { bind, .. }
                    | InputPlan::Srt { bind, .. } => Some(*bind),
                    InputPlan::Hls { .. } | InputPlan::File { .. } => None,
                }),
        );
        held.extend(r.control);
    }
    environment_with(plant, &held)
}

fn environment_with(plant: &Plant, held: &[SocketAddr]) -> Vec<Finding> {
    let mut v = Vec::new();
    // the control group's task limit (SPEC §13.5.4)
    v.push(tasks_here(plant));
    v.push(realtime(
        std::fs::read_to_string("/proc/self/limits").ok().as_deref(),
        std::fs::read_to_string("/proc/self/status").ok().as_deref(),
    ));
    // the GPU
    let node = match plant.video {
        VideoDevice::Cuda(_) => Some("/dev/nvidiactl"),
        VideoDevice::Hip(_) => Some("/dev/kfd"),
        VideoDevice::Ref => None,
    };
    if let Some(n) = node {
        v.push(if Path::new(n).exists() {
            Finding::ok(format!("video device {:?}: {n} exists", plant.video))
        } else {
            Finding::fail(format!("video device {:?}: no {n}", plant.video))
        });
    }
    // files read
    for i in &plant.inputs {
        match i {
            InputPlan::File { id, path } => v.push(readable(&format!("input {id:?}"), path)),
            InputPlan::Rtmp { id, bind, .. } => {
                v.push(free_or_held(&format!("input {id:?}"), *bind, true, held));
            }
            InputPlan::TsUdp { id, bind, .. } | InputPlan::Srt { id, bind, .. } => {
                v.push(free_or_held(&format!("input {id:?}"), *bind, false, held));
            }
            InputPlan::Hls { .. } => {}
        }
    }
    for p in plant.carriers.iter().flat_map(|c| &c.programs) {
        if let Some(s) = &p.subtitles {
            v.push(readable(&format!("service {:?} subtitles", p.service), s));
        }
    }
    if let Some(path) = &plant.schedule {
        let f = readable("schedule", path);
        if f.ok {
            let parsed = std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|t| crate::schedule::parse_with(&t, plant.leap, &plant.ratings));
            v.push(match parsed {
                Ok(m) => Finding::ok(format!("schedule {}: {} services", path.display(), m.len())),
                Err(e) => Finding::fail(format!("schedule {}: {e}", path.display())),
            });
        } else {
            v.push(f);
        }
    }
    if let Some(d) = &plant.device {
        let report = d.supervisor.mode == tb_eqam::supervisor::ReconcileMode::Report;
        v.push(
            match crate::runtime::read_credentials(&d.credentials_file, report) {
                Ok(l) if d.table_patch.enabled && l.admin.is_none() => Finding::fail(format!(
                    "modulator credentials {}: the program-table patch needs the \
                     Administrator's user name and password on lines 1 and 2",
                    d.credentials_file.display()
                )),
                Ok(l) => Finding::ok(format!(
                    "modulator credentials {}: user {:?}{}",
                    d.credentials_file.display(),
                    l.web.username(),
                    match (&l.admin, d.table_patch.enabled) {
                        (Some(a), true) => format!(
                            "; the program-table patch: user {:?} (telnet and FTP)",
                            a.username()
                        ),
                        _ => String::new(),
                    }
                )),
                Err(e) => Finding::fail(format!("modulator credentials: {e:#}")),
            },
        );
        v.push(match crate::device::Http::new(&d.base_url) {
            Ok(_) => Finding::ok(format!("modulator {}: the address resolves", d.base_url)),
            Err(e) => Finding::fail(format!("modulator {}: {e}", d.base_url)),
        });
    }
    match &plant.state {
        Some(path) => {
            v.push(writable_dir("state file", path));
            let f = crate::tables::StateFile::new(path.clone());
            for (sid, before, now) in f.reused_source_ids(&crate::runtime::source_ids(plant)) {
                v.push(Finding::fail(format!(
                    "source_id {sid}: service {before:?}'s before, now {now:?}'s (never reused)"
                )));
            }
        }
        None => v.push(Finding::ok(
            "state file: none (no [state] file and no $STATE_DIRECTORY): nothing is kept \
             across restarts",
        )),
    }
    // the output: interfaces, their queues, files written
    for i in &plant.output.interfaces {
        v.push(local_address("interface", i.address));
    }
    for c in &plant.carriers {
        match &c.destination {
            Destination::File(p) => v.push(writable_dir(&format!("carrier {}", c.id), p)),
            Destination::Udp(a) | Destination::Rtp(a) => {
                let iface = c.interface.and_then(|i| plant.output.interfaces.get(i));
                let sink = tb_output::sink::UdpSink::new(
                    *a,
                    iface.map(|i| i.address),
                    iface.map_or(1, |i| i.ttl),
                );
                let what = format!("carrier {} pacing", c.id);
                v.push(match sink.map(|mut s| s.timed_by_the_kernel()) {
                    Ok(Ok(())) => Finding::ok(format!("{what}: the kernel (fq)")),
                    Ok(Err(e)) => Finding::ok(format!("{what}: the pacer thread ({e})")),
                    Err(e) => Finding::fail(format!("{what}: socket: {e}")),
                });
            }
        }
    }
    if let Some(a) = plant.control {
        v.push(free_or_held("control API", a, true, held));
    }
    // the workers
    let live = plant
        .carriers
        .iter()
        .flat_map(|c| &c.programs)
        .any(|p| p.live.is_some() || p.standby.is_some());
    if live {
        v.push(match crate::runtime::worker_path() {
            Ok(p) => Finding::ok(format!("decoder worker: {}", p.display())),
            Err(e) => Finding::fail(format!("decoder worker: {e:#}")),
        });
    }
    let h264 = plant
        .carriers
        .iter()
        .flat_map(|c| &c.programs)
        .filter(|p| p.codec != CodecPlan::Mpeg2)
        .count();
    if h264 > 0 {
        v.push(match crate::runtime::h264_pool() {
            Ok(_) => Finding::ok(format!(
                "H.264 encoder worker: {}",
                crate::runtime::encworker_path()
                    .map_or_else(|_| "?".into(), |p| p.display().to_string())
            )),
            Err(e) => Finding::fail(format!(
                "{e:#}: the {h264} H.264 programs would have no picture (the server runs, and \
                 keeps trying to start the encoder workers)"
            )),
        });
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real-time scheduling is read from the limits and the capabilities, and is never a
    /// failure.
    #[test]
    fn real_time_scheduling_is_a_note() {
        let lim = |n: &str| {
            format!("Limit Soft Limit Hard Limit Units\nMax realtime priority     {n}  {n}\n")
        };
        let cap = |c: &str| format!("Name: x\nCapEff:\t{c}\n");
        let f = realtime(Some(&lim("0")), Some(&cap("0000000000000000")));
        assert!(
            f.ok && f.what.contains("not allowed (RLIMIT_RTPRIO 0"),
            "{f:?}"
        );
        let f = realtime(Some(&lim("50")), Some(&cap("0000000000000000")));
        assert_eq!(f.what, "real-time scheduling: allowed (RLIMIT_RTPRIO 50)");
        let f = realtime(Some(&lim("0")), Some(&cap("0000000000800000")));
        assert_eq!(f.what, "real-time scheduling: allowed (CAP_SYS_NICE)");
        let f = realtime(Some(&lim("unlimited")), None);
        assert!(f.what.contains("allowed (RLIMIT_RTPRIO"), "{f:?}");
        assert!(realtime(None, None).ok);
    }

    /// A reload in steps (SPEC §13.4: a running carrier made anew) checks each step against
    /// the ports the server holds now. Step 1 takes the carrier off, and with it the one
    /// program on the UDP input `in`, so step 1's plan holds no port; step 2 brings it back,
    /// while the server's own socket still has the port. Until 2026-12-08 the reload checked
    /// step 2 against step 1's plan alone, found the port in use, and was refused with the
    /// plan's words ("carriers are changed only at start"), which hid why.
    #[test]
    fn a_step_keeps_the_ports_the_server_holds_now() {
        use crate::config::tests::plant as text;
        const PROGRAM: &str = "live_input = \"in\"\nvideo = { format = \"480i\", max_kbps = 4000 }";
        // (the server's input has its port)
        let sock = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = sock.local_addr().unwrap().port();
        let inputs = format!("[[input.udp]]\nid = \"in\"\nbind = \"127.0.0.1:{port}\"\n");
        let now = crate::config::load(&text("", &[PROGRAM], &inputs)).unwrap();
        let step1 = crate::config::load(&format!(
            "[[carrier]]\nid = 2\ndestination = \"udp://239.1.1.2:5000\"\n{inputs}"
        ))
        .unwrap();
        let step2 = crate::config::load(
            &text("", &[PROGRAM], &inputs)
                .replace("id = 1\ndestination", "id = 1\ntsid = 0x0999\ndestination"),
        )
        .unwrap();
        let port_of = |f: &[Finding]| {
            f.iter()
                .find(|x| x.what.starts_with("input \"in\""))
                .cloned()
                .unwrap()
        };
        let alone = port_of(&environment_while_running(&step2, &[&step1]));
        assert!(!alone.ok, "the port is in use: {}", alone.what);
        let f = port_of(&environment_while_running(&step2, &[&step1, &now]));
        assert!(f.ok, "{}", f.what);
        drop(sock);
    }

    /// SPEC §13.5.4: the count the NixOS module made at evaluation, now the server's; a plan
    /// over the limit fails, under it or with no limit passes.
    #[test]
    fn a_plan_over_the_task_limit_fails() {
        let p = crate::config::load(crate::config::tests::EXAMPLE).unwrap();
        let need = tasks_needed(&p);
        // (the example: two carriers, three programs with an input or two, on the card)
        assert!(need > 128 && need < 1024, "{need}");
        assert!(tasks(&p, Some(need)).ok);
        let f = tasks(&p, Some(need - 1));
        assert!(!f.ok && f.what.contains("TasksMax"), "{f:?}");
        assert!(tasks(&p, None).ok);
        // the virtual tuner's viewers take no thread of their own (SPEC §13.6)
        let mut t = p.clone();
        t.tuner = crate::config::TunerPlan {
            max_viewers: 256,
            ring_packets: 8192,
            player_dir: None,
        };
        assert_eq!(tasks_needed(&t), need);
    }

    /// A missing file, a port in use and an address of no interface of this host are found;
    /// what is there passes.
    #[test]
    fn host_problems_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let there = dir.path().join("there.ts");
        std::fs::write(&there, b"x").unwrap();
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        let text = format!(
            "[tuning.gpu]\nkind = \"ref\"\n\
             [[output.interface]]\naddress = \"192.0.2.77\"\n\
             [control]\nbind = \"127.0.0.1:{port}\"\n\
             [guide]\nschedule_file = \"{}/nope.json\"\n\
             [[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n\
             [[carrier.program]]\nnumber = 1\nid = \"s\"\nshort_name = \"S\"\nvirtual_channel = \"20.1\"\nsource_id = 1\nlive_input = \"a\"\nstandby_input = \"b\"\n\
             video = {{ format = \"480i\", max_kbps = 4000 }}\n\
             \
             [[input.file]]\nid = \"a\"\npath = \"{}\"\n\
             [[input.file]]\nid = \"b\"\npath = \"{}/missing.ts\"\n",
            dir.path().display(),
            there.display(),
            dir.path().display()
        );
        let plant = crate::config::load(&text).unwrap();
        let f = environment(&plant);
        let failed = |s: &str| f.iter().any(|x| !x.ok && x.what.contains(s));
        let passed = |s: &str| f.iter().any(|x| x.ok && x.what.contains(s));
        assert!(passed("there.ts"), "{f:#?}");
        assert!(failed("missing.ts"), "{f:#?}");
        assert!(failed("nope.json"), "{f:#?}");
        assert!(failed("192.0.2.77"), "{f:#?}");
        assert!(failed(&format!("127.0.0.1:{port}")), "{f:#?}");
        drop(held);
    }
}
