//! The sandbox really denies things: the probe program (`src/bin/probe.rs`) is started in the
//! sandbox and reports what it could do. Assertions depend on what the machine offers: with
//! user namespaces (a workstation, the server) every layer is checked; without them (the Nix
//! build sandbox may forbid them) the namespace checks are skipped, loudly, and the layers
//! that need no privilege (Landlock, seccomp, rlimits) are still checked.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::collections::BTreeMap;
use std::io::Read;
use std::os::fd::OwnedFd;
use std::time::Duration;

use tb_sandbox::{Child, Exit, ExitStatus, Layer, Policy, Requirement, Stderr, StrictPolicy};

const PROBE: &str = env!("CARGO_BIN_EXE_tb-sandbox-probe");

struct Run {
    lines: BTreeMap<String, i32>,
    /// Single-word lines the probe wrote besides `done` (`alive`, `survived`).
    words: Vec<String>,
    landlock_abi: u32,
    done: bool,
    exit: Exit,
    child: Child,
}

/// An abstract UNIX socket listening outside the sandbox (its name is the probe's target).
fn listener() -> (OwnedFd, String) {
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};
    let name = format!("tb-sandbox-probe-{}", std::process::id());
    let s = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
    rustix::net::bind(
        &s,
        &SocketAddrUnix::new_abstract_name(name.as_bytes()).unwrap(),
    )
    .unwrap();
    rustix::net::listen(&s, 4).unwrap();
    (s, name)
}

fn start(policy: &Policy, args: &[&str]) -> (Child, std::fs::File) {
    let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
    let mut cmd = tb_sandbox::Command::new(PROBE);
    cmd.env(
        "TB_PROBE_ABSTRACT",
        format!("tb-sandbox-probe-{}", std::process::id()),
    );
    for a in args {
        cmd.arg(a);
    }
    let child = tb_sandbox::spawn(&cmd, w, policy).expect("spawn");
    (child, std::fs::File::from(r))
}

fn run(policy: &Policy, args: &[&str]) -> Run {
    let (mut child, mut out) = start(policy, args);
    let mut s = String::new();
    out.read_to_string(&mut s).unwrap();
    let exit = child.wait().unwrap();
    child.finish_reports(Duration::from_secs(1));
    let mut lines = BTreeMap::new();
    let mut landlock_abi = 0;
    let mut done = false;
    let mut words = Vec::new();
    for l in s.lines() {
        let f: Vec<&str> = l.split(' ').collect();
        match f.as_slice() {
            [stage, op, e] => {
                lines.insert(format!("{stage} {op}"), e.parse().unwrap());
            }
            ["landlock", n] => landlock_abi = n.parse().unwrap(),
            [key, n] => {
                lines.insert((*key).to_owned(), n.parse().unwrap());
            }
            ["done"] => done = true,
            [w] => words.push((*w).to_owned()),
            _ => panic!("unexpected line {l:?}"),
        }
    }
    eprintln!("confinement: {}", child.confinement());
    eprintln!("probe: {lines:?}");
    Run {
        lines,
        words,
        landlock_abi,
        done,
        exit,
        child,
    }
}

fn policy() -> Policy {
    Policy {
        stderr: Stderr::Inherit,
        ..Policy::best_effort()
    }
}

fn denied(r: &Run, key: &str) {
    let e = *r.lines.get(key).unwrap_or_else(|| panic!("no {key}"));
    assert_ne!(e, 0, "{key} succeeded in the sandbox");
}

#[test]
fn every_layer_reports_and_denies() {
    let (_l, name) = listener();
    // the listener is reachable from outside the sandbox
    {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};
        let s = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
        rustix::net::connect(
            &s,
            &SocketAddrUnix::new_abstract_name(name.as_bytes()).unwrap(),
        )
        .unwrap();
    }
    let r = run(&policy(), &["exec"]);
    assert!(r.done, "probe did not finish: {:?}", r.exit);
    assert_eq!(r.exit.status, ExitStatus::Exited(0));
    let c = r.child.confinement();
    for l in [
        Layer::NoNewPrivs,
        Layer::CloseFds,
        Layer::Rlimits,
        Layer::DeathSignal,
        Layer::NotDumpable,
        Layer::Seccomp,
    ] {
        assert!(c.in_effect(l), "{l:?} not in effect: {c}");
    }
    // after the filter (errno mode), whatever else is on
    for op in [
        "Socket",
        "ConnectUnix",
        "Network",
        "ReadPasswd",
        "WriteFile",
        "Ptrace",
        "SignalOutside",
        "Exec",
    ] {
        denied(&r, &format!("after {op}"));
    }
    assert_eq!(r.lines["after Socket"], libc::EPERM);
    assert_eq!(r.lines["after Exec"], libc::EPERM);
    assert_eq!(r.lines["after ReadPasswd"], libc::EPERM);

    if c.in_effect(Layer::UserNs) {
        assert!(c.in_effect(Layer::MountNs), "{c}");
        assert!(
            c.in_effect(Layer::PidNs) && c.in_effect(Layer::NetNs),
            "{c}"
        );
        // the namespaces alone, before the filter
        assert_eq!(r.lines["before ReadPasswd"], libc::ENOENT);
        denied(&r, "before WriteFile");
        assert_eq!(r.lines["before Network"], libc::ENETUNREACH);
        // (meaningless when this process is itself pid 1 or 2 of an outer namespace: the
        // same numbers exist inside)
        if std::process::id() > 2 {
            assert_eq!(r.lines["before SignalOutside"], libc::ESRCH);
        }
        denied(&r, "before ConnectUnix");
        denied(&r, "before Ptrace");
    } else {
        {
            let why =
                String::from("SKIPPED: no user namespaces here; namespace layers not checked");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
    }
    if c.in_effect(Layer::Landlock) {
        assert!(r.landlock_abi >= 1);
        denied(&r, "before ReadPasswd");
        denied(&r, "before WriteFile");
    } else {
        {
            let why = String::from("SKIPPED: no Landlock here");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
    }
}

#[test]
fn without_namespaces_landlock_and_seccomp_still_hold() {
    let p = Policy {
        user_ns: Requirement::Off,
        mount_ns: Requirement::Off,
        pid_ns: Requirement::Off,
        net_ns: Requirement::Off,
        ipc_ns: Requirement::Off,
        uts_ns: Requirement::Off,
        ..policy()
    };
    let r = run(&p, &[]);
    assert!(r.done);
    let c = r.child.confinement();
    assert!(!c.in_effect(Layer::UserNs));
    assert!(c.in_effect(Layer::Seccomp));
    assert_eq!(r.lines["after Socket"], libc::EPERM);
    if c.in_effect(Layer::Landlock) {
        // the host's /etc/passwd exists; Landlock denies reading it
        assert_eq!(r.lines["before ReadPasswd"], libc::EACCES);
        denied(&r, "before WriteFile");
        if r.landlock_abi >= 6 {
            // scoped signals: the server is outside the domain
            assert_eq!(r.lines["before SignalOutside"], libc::EPERM);
        }
    }
}

#[test]
fn seccomp_kill_mode_is_sigsys() {
    let r = run(&policy(), &["kill"]);
    assert!(r.done);
    assert_eq!(r.exit.status, ExitStatus::Signaled(libc::SIGSYS));
}

/// The filter decides `tgkill` and `fcntl` by their arguments. With no namespace and no
/// Landlock (so that nothing else denies), the process can signal its parent and set a
/// descriptor's owner before the filter, and neither after it; signaling itself and reading
/// descriptor flags stay allowed.
#[test]
fn the_filter_limits_tgkill_to_the_process_and_fcntl_to_descriptor_flags() {
    let off = Requirement::Off;
    let p = Policy {
        user_ns: off,
        mount_ns: off,
        pid_ns: off,
        net_ns: off,
        ipc_ns: off,
        uts_ns: off,
        landlock: off,
        ..policy()
    };
    let r = run(&p, &[]);
    assert!(r.done);
    assert_eq!(r.exit.status, ExitStatus::Exited(0));
    // nothing but the filter is in the way: before it, both are possible
    assert_eq!(r.lines["before TgkillOutside"], 0);
    assert_eq!(r.lines["before FcntlSetOwn"], 0);
    assert_eq!(r.lines["after TgkillOutside"], libc::EPERM);
    assert_eq!(r.lines["after FcntlSetOwn"], libc::EPERM);
    assert_eq!(r.lines["after TgkillSelf"], 0);
    assert_eq!(r.lines["after FcntlGetFd"], 0);
    // in kill mode the allowed forms do not kill, and each refused form does
    for arg in ["setown", "tgkill"] {
        let r = run(&p, &["kill", arg]);
        assert_eq!(r.words, ["alive"], "{arg}");
        assert_eq!(r.exit.status, ExitStatus::Signaled(libc::SIGSYS), "{arg}");
    }
    // raise(3) is tgkill of the process itself: the signal arrives, the filter does not kill
    let r = run(&p, &["kill", "crash"]);
    assert_eq!(r.exit.status, ExitStatus::Signaled(libc::SIGSEGV));
    // the same with every layer the machine offers (in a PID namespace the process is 2)
    let r = run(&policy(), &["kill", "crash"]);
    assert_eq!(r.exit.status, ExitStatus::Signaled(libc::SIGSEGV));
    let r = run(&policy(), &["kill", "tgkill"]);
    assert_eq!(r.exit.status, ExitStatus::Signaled(libc::SIGSYS));
}

/// The strict policy never yields a degraded child: where the system offers its layers (the
/// preflight says so) the child has every one of them; where it does not, the preflight
/// fails and so does the spawn, with the layer named. There is no third outcome.
#[test]
fn the_strict_policy_gives_every_layer_or_no_child() {
    let mut strict = StrictPolicy::new();
    strict.set_stderr(Stderr::Inherit);
    let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
    let cmd = tb_sandbox::Command::new(PROBE);
    match tb_sandbox::preflight(&strict) {
        Ok(()) => {
            let mut child = tb_sandbox::spawn(&cmd, w, strict.policy()).expect("spawn");
            let mut s = String::new();
            std::fs::File::from(r).read_to_string(&mut s).unwrap();
            let exit = child.wait().unwrap();
            child.finish_reports(Duration::from_secs(1));
            let c = child.confinement();
            assert_eq!(exit.status, ExitStatus::Exited(0), "{c}");
            assert!(c.missing(strict.policy().required()).is_empty(), "{c}");
            for l in Layer::ALL {
                assert!(c.satisfied(l), "{l:?}: {c}");
            }
        }
        Err(e) => {
            {
                let why =
                    format!("SKIPPED: this system does not offer the strict policy's layers: {e}");
                assert!(
                    std::env::var_os("TB_ALLOW_SKIP").is_some(),
                    "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
                );
                eprintln!("SKIPPED, NOT A PASS: {why}")
            };
            assert!(matches!(e, tb_sandbox::SpawnError::Unavailable { .. }));
            if e.to_string().contains("user-ns") {
                let r = tb_sandbox::spawn(&cmd, w, strict.policy());
                assert!(matches!(r, Err(tb_sandbox::SpawnError::Unavailable { .. })));
            }
        }
    }
}

/// The child cannot lock memory, runs below its parent, and is the first victim when memory
/// runs out, whatever the parent's own limits are (a server that pins memory has
/// `LimitMEMLOCK=infinity`).
#[test]
fn the_child_runs_below_its_parent_and_locks_no_memory() {
    let off = Requirement::Off;
    // no mount namespace and no Landlock, so that the probe can read its /proc entry
    let p = Policy {
        mount_ns: off,
        landlock: off,
        ..policy()
    };
    let r = run(&p, &[]);
    assert!(r.done);
    assert!(r.child.confinement().in_effect(Layer::Rlimits));
    assert_eq!(r.lines["memlock"], 0);
    assert_eq!(r.lines["nice"], 10);
    assert_eq!(r.lines["sched"], libc::SCHED_BATCH);
    assert_eq!(r.lines["oom"], 1000);
    // and with every layer on (no /proc there to read the last from)
    let r = run(&policy(), &[]);
    assert_eq!(
        (r.lines["memlock"], r.lines["nice"], r.lines["sched"]),
        (0, 10, libc::SCHED_BATCH)
    );
    // a policy may leave the scheduling alone
    let mut p = policy();
    p.rlimits.priority = tb_sandbox::Priority::Inherit;
    let r = run(&p, &[]);
    assert_eq!(r.lines["sched"], libc::SCHED_OTHER);
}

/// In a user namespace the task limit counts the sandbox's own tasks only (the namespace's
/// init, the program, its threads): this test process and everything else of its uid do not
/// count, and the program gets exactly the threads the limit leaves.
#[test]
fn the_task_limit_bounds_the_threads_of_the_sandbox() {
    let mut p = policy();
    p.rlimits.tasks = Some(8);
    let r = run(&p, &["threads"]);
    let c = r.child.confinement();
    if !c.in_effect(Layer::UserNs) {
        {
            let why = String::from(
                "SKIPPED: no user namespaces here; the task limit is not applied without one",
            );
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
        assert_eq!(r.lines["threads"], 64);
        return;
    }
    assert!(r.done, "{:?}", r.exit);
    assert_eq!(r.exit.setup_failed, None, "{c}");
    // 8 tasks: the init (with a PID namespace), the program's first thread, and the rest
    let others = if c.in_effect(Layer::PidNs) { 2 } else { 1 };
    assert_eq!(r.lines["threads"], 8 - others, "{c}");
    // without the limit the program gets all it asks for
    p.rlimits.tasks = None;
    let r = run(&p, &["threads"]);
    assert_eq!(r.lines["threads"], 64);
}

#[test]
fn the_programs_own_end_comes_through_its_init() {
    let r = run(&policy(), &["crash"]);
    assert_eq!(r.exit.status, ExitStatus::Signaled(libc::SIGSEGV));
    let r = run(&policy(), &["exit=7"]);
    assert_eq!(r.exit.status, ExitStatus::Exited(7));
    assert_eq!(r.exit.setup_failed, None);
}

#[test]
fn kill_through_the_pidfd_ends_the_whole_sandbox() {
    let (mut child, mut out) = start(&policy(), &["sleep"]);
    // wait for "done": the program is in its sleep
    let mut buf = [0u8; 4096];
    let mut s = String::new();
    while !s.contains("done") {
        let n = out.read(&mut buf).unwrap();
        assert!(n > 0);
        s.push_str(std::str::from_utf8(&buf[..n]).unwrap());
    }
    assert!(child.try_wait().unwrap().is_none());
    child.kill().unwrap();
    let e = child.wait().unwrap();
    assert_eq!(e.status, ExitStatus::Signaled(libc::SIGKILL));
    // the program (pid 2 of the namespace, holding the pipe) died with its init: EOF
    assert_eq!(out.read(&mut buf).unwrap(), 0);
}

/// The signals a stop sends a whole process group or control group (SIGTERM from systemd's
/// default `KillMode=control-group`, SIGINT from a terminal's Ctrl-C, SIGHUP at a hangup)
/// reach a sandboxed program at the moment they reach its parent; the parent ends its
/// workers in its own order (an encoder codes what it holds and closes its stream), so the
/// program leaves those signals to its parent and goes on until the parent kills it or dies
/// (its death signal). Production on nixark, 2026-12-09: at every stop the H.264 encoder
/// workers ended `Crash(15)` a few milliseconds before the server began its stop, their
/// last pictures lost, and the decoder workers with them: the carriers' video lapsed (S2
/// PTS-REPETITION, TR 101 290 item 2.5; H.222.0 §2.7.4) in their last second on air.
#[test]
#[ignore = "finding: a SIGTERM to the server's control group ends its workers before the server can end them in order (TR 101 290 2.5 at every stop)"]
fn a_stop_signal_to_the_group_leaves_the_program_to_its_parent() {
    let (mut child, mut out) = start(&policy(), &["sleep"]);
    let mut buf = [0u8; 4096];
    let mut s = String::new();
    while !s.contains("done") {
        let n = out.read(&mut buf).unwrap();
        assert!(n > 0);
        s.push_str(std::str::from_utf8(&buf[..n]).unwrap());
    }
    // the program: the namespace's init's child, or the child itself without a namespace
    let init = child.pid();
    let program = if child.pid_ns() {
        let kids = std::fs::read_to_string(format!("/proc/{init}/task/{init}/children")).unwrap();
        kids.split_whitespace()
            .next()
            .unwrap()
            .parse::<i32>()
            .unwrap()
    } else {
        init
    };
    let pid = rustix::process::Pid::from_raw(program).unwrap();
    for sig in [
        rustix::process::Signal::TERM,
        rustix::process::Signal::INT,
        rustix::process::Signal::HUP,
    ] {
        rustix::process::kill_process(pid, sig).unwrap();
    }
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        child.try_wait().unwrap().is_none(),
        "the program ended on a stop signal"
    );
    child.kill().unwrap();
    let e = child.wait().unwrap();
    assert_eq!(e.status, ExitStatus::Signaled(libc::SIGKILL));
}

#[test]
fn a_missing_program_is_a_setup_failure() {
    let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
    drop(r);
    let p = Policy {
        mount_ns: Requirement::Off,
        ..policy()
    };
    let cmd = tb_sandbox::Command::new("/nonexistent/program");
    let mut child = tb_sandbox::spawn(&cmd, w, &p).unwrap();
    let e = child.wait().unwrap();
    assert_eq!(e.status, ExitStatus::Exited(tb_sandbox::EXIT_SETUP));
    assert_eq!(
        e.setup_failed,
        Some((tb_sandbox::report::Stage::Exec, libc::ENOENT))
    );
}

#[test]
fn bad_policies_are_refused() {
    let (_, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
    let p = Policy {
        user_ns: Requirement::Off,
        net_ns: Requirement::Required,
        ..policy()
    };
    assert!(tb_sandbox::spawn(&tb_sandbox::Command::new(PROBE), w, &p).is_err());
    let (_, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).unwrap();
    assert!(tb_sandbox::spawn(&tb_sandbox::Command::new("relative"), w, &policy()).is_err());
}

/// A parent with more descriptors open than the child's RLIMIT_NOFILE (a server some time into
/// its run, with its GPU, sockets and other workers) still starts a child: the limit is set
/// after the descriptors are moved into place and the rest closed.
#[test]
fn a_parent_with_many_descriptors_still_starts_a_child() {
    let p = policy();
    let held: Vec<std::fs::File> = (0..2 * p.rlimits.nofile)
        .map(|_| std::fs::File::open("/dev/null").unwrap())
        .collect();
    let r = run(&p, &["exit=7"]);
    assert_eq!(r.exit.setup_failed, None, "{}", r.child.confinement());
    assert_eq!(r.exit.status, ExitStatus::Exited(7));
    drop(held);
}

/// A child's start takes nothing from the parent's other threads: the child is not a copy
/// of the parent (`CLONE_VM`, `CLONE_VFORK`), so no page of the parent is write-protected
/// and no thread of it takes a page fault for a child made, whatever the parent has mapped.
/// A thread here writes to every page of 64 MiB, round after round, and counts its own page
/// faults. After a child made as `fork` makes one (the control: it shows that the count
/// sees a copy) it takes one for each page. After the preflight and eight sandboxed children
/// it takes none. The parent also keeps what a child that shares its memory could have
/// changed: its `oom_score_adj` and that it may be dumped.
///
/// What this pins is what made ticks late in the server: each worker start copied the
/// server's address space, with every thread that faulted or mapped memory waiting for it
/// (STATUS §1.6v).
#[test]
#[allow(
    unsafe_code,
    reason = "a mapping of small pages written by address, and the fork of the control"
)]
fn a_child_s_start_costs_the_parent_s_threads_no_page_fault() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
    const PAGE: usize = 4096;
    const PAGES: usize = 16384;
    // SAFETY: a new anonymous mapping, small pages (a huge page would be one fault for 512).
    let mem = unsafe {
        let m = libc::mmap(
            std::ptr::null_mut(),
            PAGE * PAGES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        );
        assert_ne!(m, libc::MAP_FAILED);
        libc::madvise(m, PAGE * PAGES, libc::MADV_NOHUGEPAGE);
        m as usize
    };
    let (stop, rounds, faults) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicU64::new(0)),
        Arc::new(AtomicU64::new(0)),
    );
    let toucher = {
        let (stop, rounds, faults) = (stop.clone(), rounds.clone(), faults.clone());
        std::thread::spawn(move || {
            let mut n = 0u8;
            while !stop.load(SeqCst) {
                n = n.wrapping_add(1);
                for p in 0..PAGES {
                    // SAFETY: a byte inside the mapping, which outlives this thread; no
                    // other thread reads or writes it.
                    unsafe { ((mem + p * PAGE) as *mut u8).write_volatile(n) };
                }
                // (published after the round: a count read with a round number is of
                // rounds that ended)
                faults.store(tb_sandbox::sched::ThreadUse::now().minor_faults, SeqCst);
                rounds.fetch_add(1, SeqCst);
            }
        })
    };
    // the thread's faults so far, read after two more whole rounds
    let settled = || {
        let at = rounds.load(SeqCst);
        while rounds.load(SeqCst) < at + 2 {
            std::thread::sleep(Duration::from_millis(1));
        }
        faults.load(SeqCst)
    };
    let dumpable = || {
        // SAFETY: PR_GET_DUMPABLE has no memory arguments.
        unsafe { libc::prctl(libc::PR_GET_DUMPABLE) }
    };
    let oom = || std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
    let (dumpable_before, oom_before) = (dumpable(), oom());

    // the control: a copy of this process, which ends at once
    let before = settled();
    // SAFETY: the child calls `_exit` and nothing else.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // SAFETY: ends the child.
        unsafe { libc::_exit(0) }
    }
    assert!(pid > 0);
    // SAFETY: waits for the child just made.
    unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
    let copied = settled() - before;
    assert!(
        copied >= PAGES as u64 / 2,
        "the control saw {copied} faults for {PAGES} pages after a fork: the count does not see a copy"
    );

    // the sandbox's children
    let before = settled();
    let mut strict = StrictPolicy::new();
    strict.set_stderr(Stderr::Inherit);
    let _ = tb_sandbox::preflight(&strict);
    for _ in 0..8 {
        let r = run(&policy(), &[]);
        assert!(r.done, "probe did not finish: {:?}", r.exit);
    }
    let shared = settled() - before;
    stop.store(true, SeqCst);
    toucher.join().unwrap();
    assert!(
        shared < PAGES as u64 / 64,
        "a thread took {shared} page faults while nine children were made ({copied} after one fork): a child is a copy of its parent"
    );
    assert_eq!(
        dumpable(),
        dumpable_before,
        "a child changed the parent's dumpable flag"
    );
    assert_eq!(
        oom(),
        oom_before,
        "a child changed the parent's oom_score_adj"
    );
    // SAFETY: the mapping made above; the thread that wrote to it has ended.
    unsafe { libc::munmap(mem as *mut libc::c_void, PAGE * PAGES) };
}
