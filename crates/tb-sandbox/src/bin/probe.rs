//! Test helper of `tests/confine.rs`: enters the sandbox, tries what it must not be able to
//! do before and after the seccomp filter, and writes the outcomes to its IPC descriptor as
//! text lines (`<stage> <op> <errno>`), then `done`.
//!
//! Arguments: `errno` or `kill` (the filter's action); `exec` to also try `execve` after the
//! filter; `crash` to raise SIGSEGV at the end; `sleep` to sleep a minute at the end;
//! `exit=N` to exit with code N; `setown` or `tgkill` to make, after the filter, the call it
//! refuses by its argument (`fcntl(F_SETOWN)`, `tgkill` of the parent); `threads` to start
//! as many threads as it can (up to 64) and say how many.
//!
//! It also writes its resource state before the filter: `nice N`, `sched N` (the policy),
//! `memlock N` (the soft limit), `oom N` (`oom_score_adj`, where `/proc` can be read).
#![allow(unsafe_code, reason = "raise(SIGSEGV) for the crash test")]

use std::io::Write;

use tb_sandbox::probe::{FilterOp, Op, attempt, attempt_filtered};
use tb_sandbox::seccomp::{Action, Profile};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut sb = match tb_sandbox::child::enter() {
        Ok(s) => s,
        Err(_) => std::process::exit(tb_sandbox::EXIT_SETUP),
    };
    let Some(ipc) = sb.take_ipc() else {
        std::process::exit(tb_sandbox::EXIT_SETUP);
    };
    let mut out = std::fs::File::from(ipc);
    let line = |out: &mut std::fs::File, stage: &str, op: Op, e: i32| {
        let _ = writeln!(out, "{stage} {op:?} {e}");
    };
    for op in Op::SAFE {
        line(&mut out, "before", op, attempt(op));
    }
    for op in FilterOp::ALL {
        let _ = writeln!(out, "before {op:?} {}", attempt_filtered(op));
    }
    let _ = writeln!(out, "landlock {}", sb.landlock_abi());
    // SAFETY: getpriority and sched_getscheduler of this process: no memory arguments.
    let (prio, sched) = unsafe {
        (
            libc::syscall(libc::SYS_getpriority, libc::PRIO_PROCESS, 0),
            libc::sched_getscheduler(0),
        )
    };
    // (the system call returns 20 - nice)
    let _ = writeln!(out, "nice {}", 20 - prio);
    let _ = writeln!(out, "sched {sched}");
    let memlock = rustix::process::getrlimit(rustix::process::Resource::Memlock);
    let _ = writeln!(out, "memlock {}", memlock.current.map_or(-1, |v| v as i64));
    if let Some(v) = std::fs::read_to_string("/proc/self/oom_score_adj")
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
    {
        let _ = writeln!(out, "oom {v}");
    }
    let action = if args.iter().any(|a| a == "kill") {
        Action::Kill
    } else {
        Action::Errno
    };
    if sb.lock_down(Profile::Compute, action).is_err() {
        std::process::exit(tb_sandbox::EXIT_SETUP);
    }
    if action == Action::Errno {
        for op in Op::SAFE {
            line(&mut out, "after", op, attempt(op));
        }
        for op in FilterOp::ALL {
            let _ = writeln!(out, "after {op:?} {}", attempt_filtered(op));
        }
        if args.iter().any(|a| a == "exec") {
            line(&mut out, "after", Op::Exec, attempt(Op::Exec));
        }
    }
    if args.iter().any(|a| a == "threads") {
        // as many threads as the sandbox lets it have; they wait until the count is written
        let gate = std::sync::Arc::new(std::sync::Barrier::new(2));
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let mut started = Vec::new();
        for _ in 0..64 {
            let rx_gate = std::sync::Arc::clone(&gate);
            let tx = tx.clone();
            let t = std::thread::Builder::new().spawn(move || {
                let _keep = rx_gate;
                // parked until the main thread drops its receiver
                while tx.send(()).is_ok() {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            });
            match t {
                Ok(h) => started.push(h),
                Err(_) => break,
            }
        }
        let _ = writeln!(out, "threads {}", started.len());
        drop(rx);
        for h in started {
            let _ = h.join();
        }
    }
    let _ = writeln!(out, "done");
    let _ = out.flush();
    if args.iter().any(|a| a == "sleep") {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
    if args.iter().any(|a| a == "crash") {
        // SAFETY: signal(3) and raise(3) (rt_sigaction, tgkill: allowed by the filter) have no
        // memory arguments. Rust's runtime handles SIGSEGV to detect stack overflows and
        // ignores a raised one; with the default action restored it ends the process, as a
        // real fault would.
        unsafe {
            libc::signal(libc::SIGSEGV, libc::SIG_DFL);
            libc::raise(libc::SIGSEGV);
        }
    }
    if action == Action::Kill {
        // allowed by their arguments, in kill mode too
        let _ = attempt_filtered(FilterOp::TgkillSelf);
        let _ = attempt_filtered(FilterOp::FcntlGetFd);
        let _ = writeln!(out, "alive");
        let _ = out.flush();
        // refused by their arguments: the filter kills the process here
        if args.iter().any(|a| a == "setown") {
            let _ = attempt_filtered(FilterOp::FcntlSetOwn);
        }
        if args.iter().any(|a| a == "tgkill") {
            let _ = attempt_filtered(FilterOp::TgkillOutside);
        }
        if args.iter().any(|a| a == "setown" || a == "tgkill") {
            let _ = writeln!(out, "survived");
            let _ = out.flush();
            std::process::exit(0);
        }
        // outside the allow-list: the filter kills the process here
        let _ = attempt(Op::Socket);
    }
    if let Some(n) = args.iter().find_map(|a| a.strip_prefix("exit=")) {
        std::process::exit(n.parse().unwrap_or(1));
    }
}
