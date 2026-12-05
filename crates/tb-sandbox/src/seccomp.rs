//! The system-call filters (seccomp-bpf, built with `seccompiler`).
//!
//! # The worker's filter: an allow-list, three stacked programs
//!
//! 1. **Allow-list** (the decisive one): the calls a process that only computes on memory it
//!    has and talks over descriptors it has needs: memory management, threads (`clone` only
//!    with `CLONE_THREAD`), futexes, signals of its own, time, `read`/`write`/`sendmsg`/
//!    `recvmsg` on its descriptors, `close`, `fstat`, CPU affinity queries, `getrandom`,
//!    `prctl` with `PR_SET_NAME`, `PR_GET_NAME` or `PR_GET_AUXV` only (rustix reads the
//!    auxiliary vector lazily, for the vDSO), `tgkill` only to the process itself, `fcntl`
//!    only with the commands of [`FCNTL_COMPUTE`] (below). With [`Action::Kill`] anything else kills the
//!    process (`SECCOMP_RET_KILL_PROCESS`, seen by the parent as `SIGSYS`); with
//!    [`Action::Errno`] it fails with `EPERM` (tests use this to observe each denial).
//! 2. `open`, `openat`, `openat2`, `creat` fail with `EPERM` in both modes. They are on the
//!    allow-list of program 1 so that this program's answer is the one that counts: the C
//!    library opens files in a few rare paths of its own (`/proc/sys/vm/overcommit_memory`
//!    when a malloc arena shrinks, `/sys/devices/system/cpu/online`) and handles a failure
//!    there; a kill would turn those into crashes. There is nothing to open in the root anyway.
//! 3. `clone3` fails with `ENOSYS`, so that the C library falls back to `clone`, whose flags a
//!    filter can see (those of `clone3` are behind a pointer).
//!
//! The kernel runs every program on every call and the strictest answer wins (kill, then
//! errno, then allow).
//!
//! Decision, kill rather than `EPERM` in production: a decoder that makes a call outside the
//! list is either compromised or on a code path nobody has seen; in both cases a crash is
//! the safe outcome, the supervisor classifies it (`SeccompViolation`), restarts with backoff,
//! and the counter makes it visible. `EPERM` would let a compromised process probe at
//! leisure.
//!
//! # Arguments
//!
//! - **`tgkill`** is how the C library raises a signal in its own process (`raise`, `abort`,
//!   `pthread_kill`); its first argument is then the process's own thread group. Only that
//!   value is allowed (compared when the filter is built, in the process that installs it).
//!   The filter no longer relies on the PID namespace or on Landlock's signal scope to keep
//!   the worker from signaling the server's threads when those layers are off.
//! - **`fcntl`**: the commands on descriptor flags only ([`FCNTL_COMPUTE`]: `F_GETFD`,
//!   `F_SETFD`, `F_GETFL`). Traced under the worker's tests, a software worker makes one
//!   kind of `fcntl` call after the filter, `F_GETFD` (the standard library checking a
//!   descriptor it adopts); the other two are what the C library itself may ask of a
//!   descriptor (`fdopen`, `opendir`), read or set close-on-exec, and change nothing a
//!   process without `execve` can use. Everything else is outside the list: `F_SETOWN`,
//!   `F_SETOWN_EX` and `F_SETSIG` (which make the kernel send a signal of the caller's choice
//!   to a process of its choice on I/O), locks, leases, `F_NOTIFY`, `F_SETPIPE_SZ`, seals,
//!   duplication. With the GPU ([`FCNTL_GPU`]) the drivers also duplicate descriptors
//!   (`F_DUPFD`, `F_DUPFD_CLOEXEC`: Mesa and libdrm) and set status flags (`F_SETFL`); a
//!   command outside that list fails with `EPERM` there instead of killing, like the other
//!   things a driver tries and copes without: NVIDIA's driver could not be run where this
//!   was written (VA-API was), and `EPERM` denies the same.
//!
//! GPU decode ([`Profile::ComputeGpu`]) is wider by necessity, as found on the card: `ioctl`
//! (the driver's interface), and opening files (`open*`, `access`, `stat`, `readlink`):
//! the driver re-probes `/sys/module/nvidia`, `/proc/driver/nvidia` and opens device nodes
//! when a decoder is created, after the filter is in place. Landlock is what limits those
//! opens (device nodes, the read-only paths, the worker's own `/proc/self/task`). Mesa 26
//! also compares its DRM descriptors with `kcmp(KCMP_FILE)`, the one kind allowed. Still
//! refused: `execve`, `ptrace`, processes, `kill`, `connect` (kill); `socket`, `chmod`,
//! `chown`, `mknod` families, `setpriority` and `sched_set{scheduler,param,attr}` (EPERM: the
//! driver tries them and copes; NVIDIA's sets its threads' scheduling when NVDEC decodes).

use std::collections::BTreeMap;

use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, TargetArch,
};

/// `KCMP_FILE` of `kcmp(2)`: whether two descriptors are one open file.
const KCMP_FILE: u64 = 0;

/// `PR_GET_AUXV` (Linux 6.4): the process's own auxiliary vector, read-only.
const PR_GET_AUXV: u64 = 0x4155_5856;

/// The `fcntl` commands of [`Profile::Compute`]: descriptor flags, nothing else.
pub const FCNTL_COMPUTE: [i32; 3] = [libc::F_GETFD, libc::F_SETFD, libc::F_GETFL];

/// The `fcntl` commands of [`Profile::ComputeGpu`]: those of [`FCNTL_COMPUTE`], duplication
/// and status flags (what the drivers' libraries do with their device descriptors).
pub const FCNTL_GPU: [i32; 6] = [
    libc::F_GETFD,
    libc::F_SETFD,
    libc::F_GETFL,
    libc::F_SETFL,
    libc::F_DUPFD,
    libc::F_DUPFD_CLOEXEC,
];

/// What a call outside the allow-list does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Fails with `EPERM`.
    Errno,
    /// Kills the process (`SIGSYS`).
    Kill,
}

impl Action {
    /// The value reported as the seccomp layer's detail.
    pub fn code(self) -> u32 {
        match self {
            Self::Errno => 1,
            Self::Kill => 2,
        }
    }
}

/// Which allow-list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Profile {
    /// A process that computes and talks over the descriptors it has (software decode).
    Compute,
    /// [`Profile::Compute`] plus `ioctl` (GPU drivers).
    ComputeGpu,
    /// The PID namespace's init: waits and writes one record.
    Init,
}

/// A filter could not be built or installed.
#[derive(Debug, thiserror::Error)]
#[error("seccomp: {0}")]
pub struct SeccompError(pub String);

fn arch() -> Result<TargetArch, SeccompError> {
    TargetArch::try_from(std::env::consts::ARCH).map_err(|e| SeccompError(format!("{e:?}")))
}

fn compute_calls() -> Vec<i64> {
    let mut v = vec![
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_pread64,
        libc::SYS_close,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        libc::SYS_statx,
        libc::SYS_lseek,
        libc::SYS_mmap,
        libc::SYS_munmap,
        libc::SYS_mprotect,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_brk,
        libc::SYS_futex,
        libc::SYS_set_robust_list,
        libc::SYS_get_robust_list,
        libc::SYS_rseq,
        libc::SYS_sched_yield,
        libc::SYS_sched_getaffinity,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_getppid,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        libc::SYS_restart_syscall,
        libc::SYS_clock_gettime,
        libc::SYS_clock_getres,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        libc::SYS_gettimeofday,
        libc::SYS_getrandom,
        libc::SYS_recvmsg,
        libc::SYS_sendmsg,
        libc::SYS_recvfrom,
        libc::SYS_sendto,
        libc::SYS_poll,
        libc::SYS_ppoll,
        libc::SYS_getrusage,
        libc::SYS_membarrier,
        // decided by the programs stacked on this one
        libc::SYS_open,
        libc::SYS_openat,
        libc::SYS_openat2,
        libc::SYS_creat,
        libc::SYS_clone3,
    ];
    v.sort_unstable();
    v
}

fn rule(conds: Vec<SeccompCondition>) -> Result<SeccompRule, SeccompError> {
    SeccompRule::new(conds).map_err(|e| SeccompError(format!("{e:?}")))
}

fn cond(arg: u8, op: SeccompCmpOp, v: u64) -> Result<SeccompCondition, SeccompError> {
    SeccompCondition::new(arg, SeccompCmpArgLen::Qword, op, v)
        .map_err(|e| SeccompError(format!("{e:?}")))
}

/// A condition on a 32-bit argument (`int`, `pid_t`: the upper half of the register is not
/// part of the value).
fn cond32(arg: u8, op: SeccompCmpOp, v: u32) -> Result<SeccompCondition, SeccompError> {
    SeccompCondition::new(arg, SeccompCmpArgLen::Dword, op, u64::from(v))
        .map_err(|e| SeccompError(format!("{e:?}")))
}

/// One rule per allowed `fcntl` command (the second argument).
fn fcntl_rules(cmds: &[i32]) -> Result<Vec<SeccompRule>, SeccompError> {
    cmds.iter()
        .map(|c| rule(vec![cond32(1, SeccompCmpOp::Eq, *c as u32)?]))
        .collect()
}

fn compile(
    rules: BTreeMap<i64, Vec<SeccompRule>>,
    mismatch: SeccompAction,
    matched: SeccompAction,
) -> Result<BpfProgram, SeccompError> {
    let f = SeccompFilter::new(rules, mismatch, matched, arch()?)
        .map_err(|e| SeccompError(format!("{e:?}")))?;
    f.try_into()
        .map_err(|e: seccompiler::BackendError| SeccompError(format!("{e:?}")))
}

/// The programs of a profile, in the order they are installed.
pub fn build(profile: Profile, action: Action) -> Result<Vec<BpfProgram>, SeccompError> {
    let deny = match action {
        Action::Errno => SeccompAction::Errno(libc::EPERM as u32),
        Action::Kill => SeccompAction::KillProcess,
    };
    if profile == Profile::Init {
        let mut rules = BTreeMap::new();
        for n in [
            libc::SYS_wait4,
            libc::SYS_waitid,
            libc::SYS_write,
            libc::SYS_close,
            libc::SYS_exit,
            libc::SYS_exit_group,
            libc::SYS_rt_sigreturn,
            libc::SYS_rt_sigprocmask,
            libc::SYS_rt_sigaction,
            libc::SYS_restart_syscall,
            libc::SYS_munmap,
            libc::SYS_brk,
            libc::SYS_mmap,
            libc::SYS_futex,
        ] {
            rules.insert(n, vec![]);
        }
        rules.insert(
            libc::SYS_prctl,
            vec![rule(vec![cond(0, SeccompCmpOp::Eq, PR_GET_AUXV)?])?],
        );
        return Ok(vec![compile(rules, deny, SeccompAction::Allow)?]);
    }

    let mut allow: BTreeMap<i64, Vec<SeccompRule>> = BTreeMap::new();
    for n in compute_calls() {
        allow.insert(n, vec![]);
    }
    // threads only: clone(2) with CLONE_THREAD (a fork would be a new process)
    let thread = libc::CLONE_THREAD as u64;
    allow.insert(
        libc::SYS_clone,
        vec![rule(vec![cond(
            0,
            SeccompCmpOp::MaskedEq(thread),
            thread,
        )?])?],
    );
    // thread names, and the auxiliary vector (rustix reads it lazily, for the vDSO)
    allow.insert(
        libc::SYS_prctl,
        vec![
            rule(vec![cond(0, SeccompCmpOp::Eq, libc::PR_SET_NAME as u64)?])?,
            rule(vec![cond(0, SeccompCmpOp::Eq, libc::PR_GET_NAME as u64)?])?,
            rule(vec![cond(0, SeccompCmpOp::Eq, PR_GET_AUXV)?])?,
        ],
    );
    // signals to this process only: the first argument of tgkill is the caller's own thread
    // group (as the process sees itself: this runs in the process that installs the filter)
    let own = rustix::process::getpid().as_raw_nonzero().get() as u32;
    allow.insert(
        libc::SYS_tgkill,
        vec![rule(vec![cond32(0, SeccompCmpOp::Eq, own)?])?],
    );
    // descriptor flags only; with the GPU the program below answers for the other commands
    allow.insert(
        libc::SYS_fcntl,
        if profile == Profile::ComputeGpu {
            vec![]
        } else {
            fcntl_rules(&FCNTL_COMPUTE)?
        },
    );
    if profile == Profile::ComputeGpu {
        // the driver: its ioctls, and re-probing and opening its device and /proc and /sys
        // files when a decoder is created (Landlock decides which files can be opened)
        for n in [
            libc::SYS_ioctl,
            libc::SYS_sched_setaffinity,
            libc::SYS_sched_get_priority_max,
            libc::SYS_sched_get_priority_min,
            libc::SYS_sched_getparam,
            libc::SYS_sched_getscheduler,
            libc::SYS_getpriority,
            libc::SYS_uname,
            libc::SYS_access,
            libc::SYS_faccessat,
            libc::SYS_faccessat2,
            libc::SYS_readlink,
            libc::SYS_readlinkat,
            libc::SYS_stat,
            libc::SYS_lstat,
            libc::SYS_statfs,
            libc::SYS_fstatfs,
            libc::SYS_getdents64,
            libc::SYS_eventfd2,
            libc::SYS_pipe2,
            libc::SYS_dup,
            libc::SYS_dup3,
        ] {
            allow.insert(n, vec![]);
        }
        // Mesa (26 and later) asks whether two of its DRM descriptors are one open file, to
        // share a device between its drivers' screens: kcmp(pid, pid, KCMP_FILE, fd, fd). Only
        // that kind; the other kinds compare memory, files and more of two processes
        allow.insert(
            libc::SYS_kcmp,
            vec![rule(vec![cond(2, SeccompCmpOp::Eq, KCMP_FILE)?])?],
        );
    }
    let mut opens = BTreeMap::new();
    // (with the GPU, opening is allowed: the driver opens its files when a decoder is made)
    // (the driver also tries to fix device permissions and to reach the MPS control socket:
    // those fail with EPERM, as they would outside for a user, instead of killing)
    let refused: &[i64] = if profile == Profile::ComputeGpu {
        &[
            libc::SYS_creat,
            libc::SYS_chmod,
            libc::SYS_fchmod,
            libc::SYS_fchmodat,
            libc::SYS_chown,
            libc::SYS_lchown,
            libc::SYS_fchown,
            libc::SYS_fchownat,
            libc::SYS_mknod,
            libc::SYS_mknodat,
            libc::SYS_socket,
            // NVIDIA's driver sets its threads' scheduling when a decoder is created; the
            // worker runs SCHED_BATCH below the server and stays there
            libc::SYS_setpriority,
            libc::SYS_sched_setscheduler,
            libc::SYS_sched_setparam,
            libc::SYS_sched_setattr,
        ]
    } else {
        &[
            libc::SYS_open,
            libc::SYS_openat,
            libc::SYS_openat2,
            libc::SYS_creat,
        ]
    };
    for n in refused {
        opens.insert(*n, vec![]);
        // on the allow-list too, so that this program's EPERM is the answer
        allow.entry(*n).or_default();
    }
    if profile == Profile::ComputeGpu {
        // an fcntl command outside the drivers' list: EPERM (one rule: every command differs)
        let other = FCNTL_GPU
            .iter()
            .map(|c| cond32(1, SeccompCmpOp::Ne, *c as u32))
            .collect::<Result<Vec<_>, _>>()?;
        opens.insert(libc::SYS_fcntl, vec![rule(other)?]);
    }
    let mut clone3 = BTreeMap::new();
    clone3.insert(libc::SYS_clone3, vec![]);
    // the allow-list last: it does not allow seccomp(2), so nothing can be installed after it
    Ok(vec![
        compile(
            opens,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::EPERM as u32),
        )?,
        compile(
            clone3,
            SeccompAction::Allow,
            SeccompAction::Errno(libc::ENOSYS as u32),
        )?,
        compile(allow, deny, SeccompAction::Allow)?,
    ])
}

/// Installs the programs on every thread of the process (`SECCOMP_FILTER_FLAG_TSYNC`).
/// `PR_SET_NO_NEW_PRIVS` must be set (the sandbox sets it before `execve`).
pub fn install(programs: &[BpfProgram]) -> Result<(), SeccompError> {
    for p in programs {
        seccompiler::apply_filter_all_threads(p).map_err(|e| SeccompError(format!("{e:?}")))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_compile() {
        for p in [Profile::Compute, Profile::ComputeGpu, Profile::Init] {
            for a in [Action::Errno, Action::Kill] {
                let progs = build(p, a).unwrap();
                assert!(!progs.is_empty());
                assert!(progs.iter().all(|p| !p.is_empty() && p.len() < 4096));
            }
        }
    }
}
