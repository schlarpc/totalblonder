//! The parent's side: `clone` into new namespaces, set up the child's world, `execve`.
//!
//! Everything the child needs between `clone` and `execve` is prepared here first, in the
//! parent ([`Plan`]): paths as `CString`s, the id maps as bytes, the mount steps, argv and envp
//! as null-terminated pointer arrays. The child then only makes system calls on that data: no
//! allocation, no locks, no panics (rustix's raw system calls with `&CStr` arguments allocate
//! nothing; the few calls rustix lacks are made through `libc`). Each layer it puts in place
//! is reported on the report pipe as it goes; a failure of a required step is reported on the
//! status pipe and ends the child with [`EXIT_SETUP`].
//!
//! # The child is not a copy of the parent
//!
//! The child is made with `CLONE_VM` and `CLONE_VFORK` ([`clone_child`]), as `posix_spawn`
//! makes one: until its `execve` it runs in the parent's memory, on a stack of its own, and
//! the thread that made it waits. A child made as `fork` makes one (no `CLONE_VM`) is a copy:
//! the kernel copies the parent's page tables with the address space locked and
//! write-protects every private page, so the call takes time in proportion to what the parent
//! has mapped, every other thread of the parent that takes a page fault or maps memory in
//! that time waits for it, and afterwards each thread takes a fault at its first write to
//! each page. In a server whose threads keep a stream's time that is a late tick for each
//! child made (measured: STATUS §1.6v). Nothing of the parent is copied here, so a child's
//! start costs the parent's other threads nothing, whatever the parent has mapped
//! (`tests/confine.rs`, `a_child_s_start_costs_the_parent_s_threads_no_page_fault`).
//!
//! What sharing the memory asks of the child, beyond what a copy of a multi-threaded process
//! already asked (system calls only, on prepared data):
//!
//! - It never returns and frees nothing: it ends in `execve` or `_exit`.
//! - No signal handler of the parent runs in it. The parent blocks every signal around the
//!   `clone`, the child inherits that mask, sets every signal that has a handler to its
//!   default (what `execve` would do) and only then empties the mask.
//! - What it changes is its own, not the parent's: the descriptor table, the root and the
//!   working directory, the signal dispositions and the resource limits are copies (no
//!   `CLONE_FILES`, `CLONE_FS`, `CLONE_SIGHAND`, `CLONE_THREAD`); `oom_score_adj` of a
//!   `CLONE_VFORK` child is its own in the kernel; "not dumpable" is set after `execve`, on
//!   the program's own memory. The test above asserts the parent's values after children.
//!
//! # Order in the child
//!
//! 1. (`clone` made it PID 1 of new user, mount, PID, network, IPC and UTS namespaces, and
//!    gave the parent a pidfd.)
//! 2. `setgroups` deny, `uid_map` and `gid_map`: our own uid and gid, mapped to themselves.
//!    The child has every capability in its user namespace until `execve`, which drops them
//!    (the uid inside is not 0).
//! 3. Mounts: everything private; a tmpfs on `/tmp` becomes the new root; the read-only paths
//!    (default `/nix/store`) are bound in read-only with the source mount's locked flags kept;
//!    the program is bound at `/exe`; device nodes (GPU) bound read-write; `/proc` only if
//!    asked; `pivot_root`, the old root detached; the new root remounted read-only.
//! 4. Host name; `PR_SET_NO_NEW_PRIVS`; (after the descriptors) scheduling below the parent
//!    and the resource limits: no locked memory, no core, a bound on tasks in the user
//!    namespace. `oom_score_adj` 1000 is written before the root changes.
//! 5. File descriptors: the IPC descriptor to 3, the status pipe to 4, the report pipe to 5,
//!    `/dev/null` (opened by the parent) to 0 and 1, stderr to 2; everything else closed
//!    (`close_range`). Handled signals to default, `SIGPIPE` to default, the signal mask
//!    emptied.
//! 6. `execve` with an environment built from nothing.
//!
//! The death signal, `PR_SET_DUMPABLE`, Landlock and seccomp come after `execve`, in the
//! program ([`crate::child`]): `execve` clears the death signal when it drops capabilities,
//! and Landlock's ruleset is built more easily (and as safely) in a normal process.
//!
//! Without user namespaces (the kernel or a container forbids them), the child is made the
//! same way without them: the namespace layers are reported unavailable and the rest still
//! applies.

use std::ffi::{CString, OsStr, OsString, c_char, c_int};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use rustix::fs::{Mode, OFlags, StatVfsMountFlags};
use rustix::io::Errno;
use rustix::mount::{MountFlags, MountPropagationFlags, UnmountFlags};
use rustix::process::{Resource, Rlimit, WaitIdOptions};

use crate::report::{
    Confinement, Layer, LayerReport, LayerState, MAX_RECORDS, RECORD, Requirement, Stage, Status,
    parse_layer, parse_status,
};

/// Exit code of a child whose set-up failed (the same number as
/// `tb_decoder_proto::supervise::EXIT_SETUP`).
pub const EXIT_SETUP: i32 = 88;

/// File descriptor of the IPC channel in the child.
pub const FD_IPC: RawFd = 3;
/// File descriptor of the status pipe in the child.
pub const FD_STATUS: RawFd = 4;
/// File descriptor of the report pipe in the child.
pub const FD_REPORT: RawFd = 5;

/// Where the new root may be assembled before `pivot_root`: the first of these that is a
/// directory and holds none of the paths bound into the root (a tmpfs is mounted over it, in
/// the child's own mount namespace only). `/tmp` on any normal system; the Nix build sandbox
/// may have none, and has `/dev`.
const BASES: [&str; 8] = [
    "/tmp", "/mnt", "/run", "/var/tmp", "/opt", "/srv", "/home", "/dev",
];

/// The directory the new root is assembled on, if there is a usable one.
fn pick_base(sources: &[&Path]) -> Option<PathBuf> {
    BASES
        .iter()
        .map(PathBuf::from)
        .find(|b| b.is_dir() && !sources.iter().any(|s| s.starts_with(b)))
}
/// Where the program is bound in the new root.
pub const EXE: &str = "/exe";

/// How the child is scheduled against its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// As the thread that started it.
    Inherit,
    /// Below the parent: the `SCHED_BATCH` policy (a waking child does not preempt a running
    /// thread) and this nice value (0 to 19). An unprivileged process cannot undo either
    /// (lowering a nice value needs `CAP_SYS_NICE`), and the filter has no `setpriority` or
    /// `sched_setscheduler`.
    Background {
        /// The nice value.
        nice: u8,
    },
}

/// Resource limits and scheduling of the child. Always set, with no knob: `RLIMIT_CORE` 0
/// and `RLIMIT_MEMLOCK` 0 (the child inherits its parent's limits otherwise, and a server
/// that pins memory runs with a large one), and the child is the kernel's preferred victim
/// when memory runs out (`oom_score_adj` 1000), before its parent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rlimits {
    /// `RLIMIT_NOFILE`.
    pub nofile: u64,
    /// `RLIMIT_AS` in bytes (none for a GPU process: the driver reserves large address ranges).
    pub address_space: Option<u64>,
    /// `RLIMIT_CPU` in seconds (soft; `SIGXCPU`, the hard limit 5 s later is `SIGKILL`).
    pub cpu_seconds: Option<u64>,
    /// `RLIMIT_NPROC`: the most tasks (processes and threads) of the sandbox, the namespace's
    /// init and the program's first thread included. Applied **only in a user namespace**:
    /// since Linux 5.14 the kernel counts tasks per user namespace and uid, so there the
    /// limit counts the sandbox's own tasks and nothing else. Without a user namespace the
    /// count is that of the parent's uid, the parent's own threads included, and a limit
    /// small enough to bound the child would stop it from starting: it is not set then
    /// (a strict policy always has the namespace).
    pub tasks: Option<u64>,
    /// Scheduling.
    pub priority: Priority,
}

impl Default for Rlimits {
    fn default() -> Self {
        Self {
            nofile: 64,
            address_space: Some(4 << 30),
            cpu_seconds: None,
            tasks: Some(16),
            priority: Priority::Background { nice: 10 },
        }
    }
}

/// What the child gets for stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stderr {
    /// `/dev/null`.
    Null,
    /// The parent's stderr.
    Inherit,
    /// A pipe the parent reads ([`Child::stderr`]).
    Pipe,
}

/// The confinement asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// A user namespace (the other namespaces need it when unprivileged).
    pub user_ns: Requirement,
    /// A mount namespace with a minimal read-only root.
    pub mount_ns: Requirement,
    /// A PID namespace.
    pub pid_ns: Requirement,
    /// A network namespace (no interfaces).
    pub net_ns: Requirement,
    /// An IPC namespace.
    pub ipc_ns: Requirement,
    /// A UTS namespace.
    pub uts_ns: Requirement,
    /// Landlock (applied by the program in [`crate::child::enter`]).
    pub landlock: Requirement,
    /// Seccomp (applied by the program in [`crate::child::Entered::lock_down`]).
    pub seccomp: Requirement,
    /// Paths the child may read and execute (bound read-only into its root).
    pub ro_paths: Vec<PathBuf>,
    /// Device nodes the child may open read-write (GPU decode: `/dev/nvidia*`).
    pub devices: Vec<PathBuf>,
    /// Paths the program may read and write through Landlock (not bound into the root: they
    /// must exist there, like `/proc/self/task` of a mounted `/proc`).
    pub landlock_rw: Vec<PathBuf>,
    /// Mount a `/proc` of the PID namespace.
    pub proc: bool,
    /// Resource limits.
    pub rlimits: Rlimits,
    /// stderr of the child.
    pub stderr: Stderr,
}

impl Policy {
    /// **For tests and development only.** Everything on, but best effort for what needs
    /// kernel support beyond the basics (the namespaces, Landlock): where the system does not
    /// offer a layer the child runs without it, with a warning. Only seccomp is required (any
    /// kernel this runs on has it). A server uses [`StrictPolicy`], which cannot express this.
    pub fn best_effort() -> Self {
        Self {
            user_ns: Requirement::BestEffort,
            mount_ns: Requirement::BestEffort,
            pid_ns: Requirement::BestEffort,
            net_ns: Requirement::BestEffort,
            ipc_ns: Requirement::BestEffort,
            uts_ns: Requirement::BestEffort,
            landlock: Requirement::BestEffort,
            seccomp: Requirement::Required,
            ro_paths: vec![PathBuf::from("/nix/store")],
            devices: Vec::new(),
            landlock_rw: Vec::new(),
            proc: false,
            rlimits: Rlimits::default(),
            stderr: Stderr::Pipe,
        }
    }

    /// The layers this policy requires.
    pub fn required(&self) -> Vec<Layer> {
        let mut v = vec![Layer::NoNewPrivs, Layer::CloseFds, Layer::Rlimits];
        for (l, r) in [
            (Layer::UserNs, self.user_ns),
            (Layer::MountNs, self.mount_ns),
            (Layer::PidNs, self.pid_ns),
            (Layer::NetNs, self.net_ns),
            (Layer::IpcNs, self.ipc_ns),
            (Layer::UtsNs, self.uts_ns),
            (Layer::Landlock, self.landlock),
            (Layer::Seccomp, self.seccomp),
        ] {
            if r == Requirement::Required {
                v.push(l);
            }
        }
        v
    }

    fn namespaces(&self) -> [(Layer, Requirement, u64); 6] {
        [
            (Layer::UserNs, self.user_ns, libc::CLONE_NEWUSER as u64),
            (Layer::MountNs, self.mount_ns, libc::CLONE_NEWNS as u64),
            (Layer::PidNs, self.pid_ns, libc::CLONE_NEWPID as u64),
            (Layer::NetNs, self.net_ns, libc::CLONE_NEWNET as u64),
            (Layer::IpcNs, self.ipc_ns, libc::CLONE_NEWIPC as u64),
            (Layer::UtsNs, self.uts_ns, libc::CLONE_NEWUTS as u64),
        ]
    }
}

/// The policy of production: every namespace, Landlock and seccomp are required, so a child
/// either has every layer or is not started (or is killed when its report shows one missing).
/// The type has no way to lower a requirement: its layers are set by [`StrictPolicy::new`]
/// and only what the child may see (paths, devices, limits, where its stderr goes) can be
/// changed. Code that takes a `StrictPolicy` therefore cannot be handed a degraded sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrictPolicy(Policy);

impl StrictPolicy {
    /// Every layer required; `/nix/store` readable; the default limits; stderr on a pipe.
    pub fn new() -> Self {
        Self(Policy {
            user_ns: Requirement::Required,
            mount_ns: Requirement::Required,
            pid_ns: Requirement::Required,
            net_ns: Requirement::Required,
            ipc_ns: Requirement::Required,
            uts_ns: Requirement::Required,
            landlock: Requirement::Required,
            seccomp: Requirement::Required,
            ..Policy::best_effort()
        })
    }

    /// The policy, to read (and to pass to [`spawn()`]).
    pub fn policy(&self) -> &Policy {
        &self.0
    }

    /// The paths the child may read and execute.
    pub fn ro_paths_mut(&mut self) -> &mut Vec<PathBuf> {
        &mut self.0.ro_paths
    }

    /// The device nodes the child may open.
    pub fn devices_mut(&mut self) -> &mut Vec<PathBuf> {
        &mut self.0.devices
    }

    /// The resource limits.
    pub fn rlimits_mut(&mut self) -> &mut Rlimits {
        &mut self.0.rlimits
    }

    /// Where the child's stderr goes.
    pub fn set_stderr(&mut self, stderr: Stderr) {
        self.0.stderr = stderr;
    }
}

impl Default for StrictPolicy {
    fn default() -> Self {
        Self::new()
    }
}

/// Whether this system offers what a [`StrictPolicy`] requires, found out without starting
/// the program: the namespaces by making them once (a child that exits at once, made as
/// [`spawn()`] makes one: a pool may be made, and this called, while the server is on air),
/// Landlock by asking the kernel for its ABI. A server calls this at start-up, so that a
/// system without user namespaces (a kernel setting, a container, a unit with
/// `RestrictNamespaces=`) fails the start instead of failing each decoder later. It does not
/// replace the report of each child: the mount set-up and the filter are checked there.
pub fn preflight(policy: &StrictPolicy) -> Result<(), SpawnError> {
    let mut flags = 0u64;
    for (_, _, f) in policy.policy().namespaces() {
        flags |= f;
    }
    extern "C" fn exit_at_once(_: *mut libc::c_void) -> c_int {
        // SAFETY: ends the child at once, without running anything else in the parent's
        // memory.
        unsafe { libc::_exit(0) }
    }
    let pidfd = match clone_child(flags, exit_at_once, std::ptr::null_mut()) {
        Ok((_, pidfd)) => pidfd,
        Err(errno) => {
            return Err(SpawnError::Unavailable {
                layer: Layer::UserNs.name(),
                errno,
            });
        }
    };
    loop {
        match rustix::process::waitid(
            rustix::process::WaitId::PidFd(pidfd.as_fd()),
            WaitIdOptions::EXITED,
        ) {
            Err(Errno::INTR) => {}
            Err(e) => return Err(sys("waitid")(e)),
            Ok(_) => break,
        }
    }
    // SAFETY: landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION) creates
    // nothing and returns the ABI version (or fails): no memory is read or written.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if abi < 1 {
        return Err(SpawnError::Unavailable {
            layer: Layer::Landlock.name(),
            errno: if abi < 0 { last_errno() } else { Errno::NOSYS },
        });
    }
    Ok(())
}

/// `LANDLOCK_CREATE_RULESET_VERSION`: ask `landlock_create_ruleset` for the ABI version.
const LANDLOCK_CREATE_RULESET_VERSION: u32 = 1;

/// A program to run in the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    program: PathBuf,
    args: Vec<OsString>,
    env: Vec<(OsString, OsString)>,
}

impl Command {
    /// The program at this absolute path.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
        }
    }

    /// Adds an argument.
    pub fn arg(&mut self, a: impl Into<OsString>) -> &mut Self {
        self.args.push(a.into());
        self
    }

    /// Adds an environment variable (the child's environment starts empty).
    pub fn env(&mut self, k: impl Into<OsString>, v: impl Into<OsString>) -> &mut Self {
        self.env.push((k.into(), v.into()));
        self
    }

    /// The program.
    pub fn program(&self) -> &Path {
        &self.program
    }
}

/// Why a child could not be started.
#[derive(Debug, thiserror::Error)]
pub enum SpawnError {
    /// The policy or the command cannot be used as given.
    #[error("sandbox: {0}")]
    BadPolicy(String),
    /// A required layer is not available on this system.
    #[error("sandbox: required layer {layer} unavailable: {errno}")]
    Unavailable {
        /// The layer.
        layer: &'static str,
        /// Why.
        errno: Errno,
    },
    /// A system call of the parent failed.
    #[error("sandbox: {what}: {errno}")]
    Sys {
        /// The call.
        what: &'static str,
        /// The error.
        errno: Errno,
    },
}

fn sys(what: &'static str) -> impl FnOnce(Errno) -> SpawnError {
    move |errno| SpawnError::Sys { what, errno }
}

fn cstr(what: &str, s: &OsStr) -> Result<CString, SpawnError> {
    CString::new(s.as_bytes()).map_err(|_| SpawnError::BadPolicy(format!("{what}: NUL byte")))
}

/// A path that is absolute and has no `.` or `..` components.
fn clean_abs(p: &Path) -> Result<(), SpawnError> {
    if !p.is_absolute()
        || p.components()
            .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(SpawnError::BadPolicy(format!(
            "{}: not an absolute normal path",
            p.display()
        )));
    }
    if p.as_os_str().as_bytes().contains(&b':') {
        // the manifest separates paths with ':'
        return Err(SpawnError::BadPolicy(format!(
            "{}: ':' in a path",
            p.display()
        )));
    }
    Ok(())
}

/// One step of the mount set-up.
#[derive(Debug)]
enum Step {
    Mkdir(CString),
    Touch(CString),
    Bind { src: CString, dst: CString },
    RemountRo { dst: CString, flags: MountFlags },
    Proc(CString),
}

/// The locked flags of the mount holding `p` (a remount in a user namespace must keep them),
/// plus read-only.
fn ro_flags(p: &Path) -> Result<MountFlags, SpawnError> {
    let st = rustix::fs::statvfs(p).map_err(sys("statvfs"))?;
    let f = st.f_flag;
    let mut m = MountFlags::BIND | MountFlags::RDONLY;
    for (s, mf) in [
        (StatVfsMountFlags::NOSUID, MountFlags::NOSUID),
        (StatVfsMountFlags::NODEV, MountFlags::NODEV),
        (StatVfsMountFlags::NOEXEC, MountFlags::NOEXEC),
        (StatVfsMountFlags::NOATIME, MountFlags::NOATIME),
        (StatVfsMountFlags::NODIRATIME, MountFlags::NODIRATIME),
        (StatVfsMountFlags::RELATIME, MountFlags::RELATIME),
    ] {
        if f.contains(s) {
            m |= mf;
        }
    }
    Ok(m)
}

fn under_base(base: &Path, p: &Path) -> Result<CString, SpawnError> {
    let mut s = OsString::from(base.as_os_str());
    s.push(p.as_os_str());
    cstr("path", &s)
}

/// The mount steps that build the new root under `base`.
fn mount_steps(policy: &Policy, program: &Path, base: &Path) -> Result<Vec<Step>, SpawnError> {
    let mut steps = Vec::new();
    let mut made: Vec<PathBuf> = Vec::new();
    let mut mkdirs =
        |steps: &mut Vec<Step>, p: &Path, include_self: bool| -> Result<(), SpawnError> {
            let mut anc: Vec<&Path> = p.ancestors().skip(usize::from(!include_self)).collect();
            anc.reverse();
            for a in anc {
                if a == Path::new("/") || made.iter().any(|m| m == a) {
                    continue;
                }
                made.push(a.to_owned());
                steps.push(Step::Mkdir(under_base(base, a)?));
            }
            Ok(())
        };
    for p in &policy.ro_paths {
        clean_abs(p)?;
        let meta = std::fs::metadata(p)
            .map_err(|e| SpawnError::BadPolicy(format!("{}: {e}", p.display())))?;
        mkdirs(&mut steps, p, meta.is_dir())?;
        if !meta.is_dir() {
            steps.push(Step::Touch(under_base(base, p)?));
        }
        let dst = under_base(base, p)?;
        steps.push(Step::Bind {
            src: cstr("path", p.as_os_str())?,
            dst: dst.clone(),
        });
        steps.push(Step::RemountRo {
            dst,
            flags: ro_flags(p)?,
        });
    }
    for d in &policy.devices {
        clean_abs(d)?;
        mkdirs(&mut steps, d, false)?;
        steps.push(Step::Touch(under_base(base, d)?));
        steps.push(Step::Bind {
            src: cstr("path", d.as_os_str())?,
            dst: under_base(base, d)?,
        });
    }
    let exe = under_base(base, Path::new(EXE))?;
    steps.push(Step::Touch(exe.clone()));
    steps.push(Step::Bind {
        src: cstr("program", program.as_os_str())?,
        dst: exe.clone(),
    });
    steps.push(Step::RemountRo {
        dst: exe,
        flags: ro_flags(program)?,
    });
    if policy.proc {
        let p = under_base(base, Path::new("/proc"))?;
        steps.push(Step::Mkdir(p.clone()));
        steps.push(Step::Proc(p));
    }
    Ok(steps)
}

/// Everything the child uses between `clone` and `execve`, prepared by the parent.
struct Plan {
    uid_map: Vec<u8>,
    gid_map: Vec<u8>,
    steps: Vec<Step>,
    base: CString,
    /// `<base>/.oldroot`, where `pivot_root` puts the old root.
    oldroot: CString,
    oldroot_abs: CString,
    rlimits: Vec<(Resource, Rlimit)>,
    /// The nice value of [`Priority::Background`].
    nice: Option<c_int>,
    /// `execve` path after `pivot_root`, and without it.
    exec_ns: CString,
    exec_plain: CString,
    /// Kept alive for the pointer arrays.
    _argv: Vec<CString>,
    _envp: Vec<CString>,
    argv_ptrs: Vec<*const c_char>,
    envp_ptrs: Vec<*const c_char>,
    /// Source descriptors of the child's 0..=5 (`None` for 2: inherit).
    fds: [Option<RawFd>; 6],
    report: RawFd,
    status: RawFd,
    mount_required: bool,
    uts: bool,
    empty_sigset: libc::sigset_t,
}

/// The stack of a child until its `execve`: memory of its own in the parent's address space,
/// with a page that cannot be touched below it.
struct ChildStack {
    base: *mut libc::c_void,
}

impl ChildStack {
    /// What the child may use. Its frames are a few arrays of descriptors and one record.
    const BYTES: usize = 256 << 10;
    const GUARD: usize = 4096;

    fn new() -> Result<Self, Errno> {
        // SAFETY: a new anonymous mapping at an address the kernel chooses; nothing else
        // refers to it.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                Self::GUARD + Self::BYTES,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_STACK,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(last_errno());
        }
        let stack = Self { base };
        // SAFETY: the lowest page of the mapping just made.
        if unsafe { libc::mprotect(base, Self::GUARD, libc::PROT_NONE) } < 0 {
            return Err(last_errno());
        }
        Ok(stack)
    }

    /// The address above the stack's last byte (a multiple of 16: the mapping is whole
    /// pages), which is where a stack starts.
    fn top(&self) -> *mut libc::c_void {
        // SAFETY: one past the end of the mapping, the same allocation.
        unsafe { self.base.add(Self::GUARD + Self::BYTES) }
    }
}

impl Drop for ChildStack {
    fn drop(&mut self) {
        // SAFETY: the mapping `new` made, of this size; the child that ran on it has called
        // `execve` or ended (the parent's thread waited for that).
        unsafe { libc::munmap(self.base, Self::GUARD + Self::BYTES) };
    }
}

/// Makes a child process that runs `entry(arg)` in this process's memory, on a stack of its
/// own, while the calling thread waits until the child has called `execve` or ended
/// (`CLONE_VM`, `CLONE_VFORK`; the module's documentation says why, and what `entry` may
/// do). `namespaces`: the `CLONE_NEW*` flags. Returns the child's pid and its pidfd.
///
/// Every signal is blocked in the calling thread for the call, and so in the child when it
/// starts: a handler of this process must not run in the child, in this process's memory.
fn clone_child(
    namespaces: u64,
    entry: extern "C" fn(*mut libc::c_void) -> c_int,
    arg: *mut libc::c_void,
) -> Result<(i32, OwnedFd), Errno> {
    let stack = ChildStack::new()?;
    let flags = namespaces as c_int
        | libc::CLONE_VM
        | libc::CLONE_VFORK
        | libc::CLONE_PIDFD
        | libc::SIGCHLD;
    let mut pidfd: c_int = -1;
    // SAFETY: an all-zero sigset_t is a valid value for sigfillset to set, and for
    // pthread_sigmask to write the old mask to; both are on this stack.
    let (mut all, mut old): (libc::sigset_t, libc::sigset_t) =
        unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
    // SAFETY: as above; the calls change this thread's signal mask only.
    unsafe {
        libc::sigfillset(&raw mut all);
        libc::pthread_sigmask(libc::SIG_SETMASK, &raw const all, &raw mut old);
    }
    // SAFETY: `clone` with CLONE_VM and CLONE_VFORK: the child runs `entry` on `stack`, which
    // is its alone, and this thread does not run again until the child has called `execve` or
    // ended, so what `arg` points to (on this thread's stack and heap) is not changed under
    // the child and outlives it. `entry` never returns and only makes system calls (the
    // callers' contract). With CLONE_PIDFD the pidfd is stored through the parent-tid
    // argument. The child gets the calling thread's thread pointer, which it uses for
    // `errno` only; this thread reads `errno` after the call only when the call failed.
    let r = unsafe {
        libc::clone(
            entry,
            stack.top(),
            flags,
            arg,
            &raw mut pidfd,
            std::ptr::null_mut::<libc::c_void>(),
            std::ptr::null_mut::<libc::c_void>(),
        )
    };
    let failed = (r < 0).then(last_errno);
    // SAFETY: restores the mask read above.
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &raw const old, std::ptr::null_mut()) };
    if let Some(errno) = failed {
        return Err(errno);
    }
    // SAFETY: clone succeeded with CLONE_PIDFD, so `pidfd` is a new descriptor this process
    // owns.
    Ok((r, unsafe { OwnedFd::from_raw_fd(pidfd) }))
}

/// What [`child_entry`] is given.
struct Entry<'a> {
    plan: &'a Plan,
    in_ns: bool,
}

/// The child's first function: [`child_main`] on the parent's plan.
extern "C" fn child_entry(arg: *mut libc::c_void) -> c_int {
    // SAFETY: `spawn` passes a pointer to an `Entry` on its stack, and waits (CLONE_VFORK)
    // for as long as this child uses it.
    let e = unsafe { &*arg.cast::<Entry<'_>>() };
    child_main(e.plan, e.in_ns)
}

/// A sandboxed child process.
#[derive(Debug)]
pub struct Child {
    pid: i32,
    pidfd: OwnedFd,
    status: OwnedFd,
    report: Option<OwnedFd>,
    report_buf: Vec<u8>,
    records: usize,
    stderr: Option<OwnedFd>,
    confinement: Confinement,
    pid_ns: bool,
    exit: Option<Exit>,
}

/// How a child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStatus {
    /// `exit(code)`.
    Exited(i32),
    /// A signal.
    Signaled(i32),
}

/// The end of a child: the program's own status when known (with a PID namespace, its init
/// reports it), and the set-up failure if there was one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exit {
    /// The program's status (or the init's, when the init was killed before it could say).
    pub status: ExitStatus,
    /// The child never ran the program: this stage failed with this error number.
    pub setup_failed: Option<(Stage, i32)>,
}

/// Starts `cmd` in the sandbox `policy` describes, with `ipc` as its descriptor 3.
pub fn spawn(cmd: &Command, ipc: OwnedFd, policy: &Policy) -> Result<Child, SpawnError> {
    clean_abs(&cmd.program)?;
    let mut confinement = Confinement::default();
    let use_ns = policy.user_ns != Requirement::Off;
    if !use_ns
        && let Some((l, _, _)) = policy
            .namespaces()
            .iter()
            .find(|(_, r, _)| *r == Requirement::Required)
    {
        return Err(SpawnError::BadPolicy(format!(
            "{} is required but the user namespace is off (unprivileged namespaces need it)",
            l.name()
        )));
    }

    // pipes: (read, write), both close-on-exec; the child moves its ends into place
    let (status_r, status_w) =
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(sys("pipe"))?;
    let (report_r, report_w) =
        rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(sys("pipe"))?;
    let (stderr_r, stderr_w) = match policy.stderr {
        Stderr::Pipe => {
            let (r, w) =
                rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC).map_err(sys("pipe"))?;
            (Some(r), Some(w))
        }
        _ => (None, None),
    };
    let devnull = rustix::fs::open(c"/dev/null", OFlags::RDWR | OFlags::CLOEXEC, Mode::empty())
        .map_err(sys("open /dev/null"))?;

    let mut env: Vec<(OsString, OsString)> = cmd.env.clone();
    let req = |r: Requirement| match r {
        Requirement::Required => "required",
        Requirement::BestEffort => "best-effort",
        Requirement::Off => "off",
    };
    env.push(("TB_SANDBOX".into(), "1".into()));
    env.push(("TB_SANDBOX_LANDLOCK".into(), req(policy.landlock).into()));
    env.push(("TB_SANDBOX_SECCOMP".into(), req(policy.seccomp).into()));
    env.push((
        "TB_SANDBOX_PPID".into(),
        rustix::process::getpid()
            .as_raw_nonzero()
            .to_string()
            .into(),
    ));
    let join = |ps: &[PathBuf]| -> OsString {
        let mut s = OsString::new();
        for (i, p) in ps.iter().enumerate() {
            if i > 0 {
                s.push(":");
            }
            s.push(p.as_os_str());
        }
        s
    };

    let argv0 = cmd
        .program
        .file_name()
        .map(OsStr::to_owned)
        .unwrap_or_else(|| "program".into());
    let mut argv = vec![cstr("argv", &argv0)?];
    for a in &cmd.args {
        argv.push(cstr("argv", a)?);
    }

    let uid = rustix::process::getuid().as_raw();
    let gid = rustix::process::getgid().as_raw();
    let mut rl = vec![
        (
            Resource::Nofile,
            Rlimit {
                current: Some(policy.rlimits.nofile),
                maximum: Some(policy.rlimits.nofile),
            },
        ),
        (
            Resource::Core,
            Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        ),
        (
            Resource::Memlock,
            Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        ),
    ];
    if let Some(a) = policy.rlimits.address_space {
        rl.push((
            Resource::As,
            Rlimit {
                current: Some(a),
                maximum: Some(a),
            },
        ));
    }
    if let Some(c) = policy.rlimits.cpu_seconds {
        rl.push((
            Resource::Cpu,
            Rlimit {
                current: Some(c),
                maximum: Some(c + 5),
            },
        ));
    }

    let mount = use_ns && policy.mount_ns != Requirement::Off;
    let base = {
        let mut sources: Vec<&Path> = policy.ro_paths.iter().map(PathBuf::as_path).collect();
        sources.extend(policy.devices.iter().map(PathBuf::as_path));
        sources.push(&cmd.program);
        pick_base(&sources)
    };
    let mount = mount && base.is_some();
    let base = base.unwrap_or_default();
    let mut steps = if mount {
        mount_steps(policy, &cmd.program, &base)?
    } else {
        Vec::new()
    };
    // in the plain case the program reads its own path; in the namespace it is /exe
    let mut ro_plain = policy.ro_paths.clone();
    ro_plain.push(cmd.program.clone());
    let mut ro_ns = policy.ro_paths.clone();
    ro_ns.push(PathBuf::from(EXE));
    if policy.proc {
        // Landlock read rights on the /proc that is mounted for the program
        ro_ns.push(PathBuf::from("/proc"));
    }

    let mut flags = 0u64;
    for (_, r, f) in policy.namespaces() {
        if use_ns && r != Requirement::Off {
            flags |= f;
        }
    }

    // two attempts: with the namespaces, then (if none is required) without
    let attempts: &[u64] = if flags != 0 { &[flags, 0] } else { &[0] };
    let mut last_err = Errno::INVAL;
    for (i, &f) in attempts.iter().enumerate() {
        if i > 0 {
            let required: Vec<_> = policy
                .namespaces()
                .iter()
                .filter(|(_, r, _)| *r == Requirement::Required)
                .map(|(l, _, _)| l.name())
                .collect();
            if let Some(layer) = required.first() {
                return Err(SpawnError::Unavailable {
                    layer,
                    errno: last_err,
                });
            }
            tracing::warn!(error = %last_err, "sandbox: no user namespace; namespaces are OFF for this child");
        }
        let in_ns = f != 0;
        let mut env = env.clone();
        env.push((
            "TB_SANDBOX_PIDNS".into(),
            if in_ns && f & libc::CLONE_NEWPID as u64 != 0 {
                "1"
            } else {
                "0"
            }
            .into(),
        ));
        let pivot = in_ns && f & libc::CLONE_NEWNS as u64 != 0 && !steps.is_empty();
        env.push((
            "TB_SANDBOX_RO".into(),
            join(if pivot { &ro_ns } else { &ro_plain }),
        ));
        env.push(("TB_SANDBOX_DEV".into(), join(&policy.devices)));
        env.push(("TB_SANDBOX_RW".into(), join(&policy.landlock_rw)));
        let envp: Vec<CString> = env
            .iter()
            .map(|(k, v)| {
                let mut s = k.clone();
                s.push("=");
                s.push(v);
                cstr("environment", &s)
            })
            .collect::<Result<_, _>>()?;
        let mut argv_ptrs: Vec<*const c_char> = argv.iter().map(|a| a.as_ptr()).collect();
        argv_ptrs.push(std::ptr::null());
        let mut envp_ptrs: Vec<*const c_char> = envp.iter().map(|a| a.as_ptr()).collect();
        envp_ptrs.push(std::ptr::null());
        // SAFETY: an all-zero sigset_t is a valid value to pass to sigemptyset, which sets it.
        let mut empty_sigset: libc::sigset_t = unsafe { std::mem::zeroed() };
        // SAFETY: `empty_sigset` is a valid, writable sigset_t.
        unsafe { libc::sigemptyset(&raw mut empty_sigset) };
        let plan = Plan {
            uid_map: format!("{uid} {uid} 1\n").into_bytes(),
            gid_map: format!("{gid} {gid} 1\n").into_bytes(),
            steps: if pivot {
                std::mem::take(&mut steps)
            } else {
                Vec::new()
            },
            base: cstr("base", base.as_os_str())?,
            oldroot: cstr("base", base.join(".oldroot").as_os_str())?,
            oldroot_abs: cstr("base", OsStr::new("/.oldroot"))?,
            rlimits: {
                let mut rl = rl.clone();
                // counted per user namespace: only there does it bound the child alone
                if let Some(n) = policy.rlimits.tasks
                    && f & libc::CLONE_NEWUSER as u64 != 0
                {
                    rl.push((
                        Resource::Nproc,
                        Rlimit {
                            current: Some(n),
                            maximum: Some(n),
                        },
                    ));
                }
                rl
            },
            nice: match policy.rlimits.priority {
                Priority::Inherit => None,
                Priority::Background { nice } => Some(c_int::from(nice.min(19))),
            },
            exec_ns: cstr("exe", OsStr::new(EXE))?,
            exec_plain: cstr("program", cmd.program.as_os_str())?,
            _argv: argv.clone(),
            _envp: envp,
            argv_ptrs,
            envp_ptrs,
            fds: [
                Some(devnull.as_raw_fd()),
                Some(devnull.as_raw_fd()),
                match policy.stderr {
                    Stderr::Null => Some(devnull.as_raw_fd()),
                    Stderr::Inherit => None,
                    Stderr::Pipe => stderr_w.as_ref().map(AsRawFd::as_raw_fd),
                },
                Some(ipc.as_raw_fd()),
                Some(status_w.as_raw_fd()),
                Some(report_w.as_raw_fd()),
            ],
            report: report_w.as_raw_fd(),
            status: status_w.as_raw_fd(),
            mount_required: policy.mount_ns == Requirement::Required,
            uts: in_ns && f & libc::CLONE_NEWUTS as u64 != 0,
            empty_sigset,
        };
        let pivot_planned = !plan.steps.is_empty();
        let entry = Entry { plan: &plan, in_ns };
        // The child runs `child_main`, which only makes system calls on `plan` and never
        // returns; this thread waits in the call until the child's `execve` (or its end).
        let made = clone_child(f, child_entry, (&raw const entry).cast_mut().cast());
        let (pid, pidfd) = match made {
            Ok(c) => c,
            Err(e) => {
                last_err = e;
                if f == 0 {
                    return Err(SpawnError::Sys {
                        what: "clone",
                        errno: last_err,
                    });
                }
                continue;
            }
        };
        drop(plan);
        for (l, req, bit) in policy.namespaces() {
            let st = if req == Requirement::Off || !use_ns {
                LayerReport::new(l, LayerState::Off, 0, 0)
            } else if f & bit != 0 {
                LayerReport::applied(l, 0)
            } else {
                LayerReport::new(l, LayerState::Unavailable, last_err.raw_os_error(), 0)
            };
            // the mount namespace's minimal root is reported by the child, unless there was
            // no directory to build it on
            if l == Layer::MountNs && st.state == LayerState::Applied {
                if !pivot_planned {
                    confinement.set(LayerReport::new(
                        l,
                        LayerState::Unavailable,
                        libc::ENOENT,
                        0,
                    ));
                }
            } else {
                confinement.set(st);
            }
        }
        rustix::io::ioctl_fionbio(&report_r, true).map_err(sys("fionbio"))?;
        rustix::io::ioctl_fionbio(&status_r, true).map_err(sys("fionbio"))?;
        if let Some(e) = &stderr_r {
            rustix::io::ioctl_fionbio(e, true).map_err(sys("fionbio"))?;
        }
        return Ok(Child {
            pid,
            pidfd,
            status: status_r,
            report: Some(report_r),
            report_buf: Vec::new(),
            records: 0,
            stderr: stderr_r,
            confinement,
            pid_ns: in_ns && f & libc::CLONE_NEWPID as u64 != 0,
            exit: None,
        });
    }
    Err(SpawnError::Sys {
        what: "clone",
        errno: last_err,
    })
}

// ---------------------------------------------------------------------------------------------
// The child, between clone and execve, in the parent's memory. No allocation, no panics,
// system calls only; it never returns.

fn report(fd: RawFd, r: LayerReport) {
    // SAFETY: `fd` is a descriptor of this process (the report pipe) for the duration.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) };
    let _ = rustix::io::write(fd, &r.encode());
}

/// The errno of the last failed libc call (no allocation: usable in the child).
fn last_errno() -> Errno {
    // SAFETY: __errno_location returns this thread's errno slot, always valid to read.
    Errno::from_raw_os_error(unsafe { *libc::__errno_location() })
}

fn fail(status: RawFd, stage: Stage, e: Errno) -> ! {
    // SAFETY: as in `report`.
    let fd = unsafe { BorrowedFd::borrow_raw(status) };
    let _ = rustix::io::write(
        fd,
        &Status::SetupFailed {
            stage,
            errno: e.raw_os_error(),
        }
        .encode(),
    );
    // SAFETY: ends the child at once, without running anything else in the parent's memory.
    unsafe { libc::_exit(EXIT_SETUP) }
}

fn write_file(path: &std::ffi::CStr, data: &[u8]) -> Result<(), Errno> {
    let fd = rustix::fs::open(path, OFlags::WRONLY | OFlags::CLOEXEC, Mode::empty())?;
    let n = rustix::io::write(&fd, data)?;
    if n != data.len() {
        return Err(Errno::IO);
    }
    Ok(())
}

/// The mount set-up. `Err((pivoted, step, errno))`.
fn mounts(p: &Plan) -> Result<(), (bool, u32, Errno)> {
    let at = |i: u32| move |e: Errno| (false, i, e);
    rustix::mount::mount_change(
        c"/",
        MountPropagationFlags::REC | MountPropagationFlags::PRIVATE,
    )
    .map_err(at(0))?;
    rustix::mount::mount(
        c"tmpfs",
        p.base.as_c_str(),
        c"tmpfs",
        MountFlags::NOSUID | MountFlags::NODEV,
        c"mode=0755,size=64k",
    )
    .map_err(at(1))?;
    let mut i = 2u32;
    for s in &p.steps {
        let r = match s {
            Step::Mkdir(d) => match rustix::fs::mkdir(d.as_c_str(), Mode::from_raw_mode(0o755)) {
                Err(Errno::EXIST) => Ok(()),
                r => r,
            },
            Step::Touch(f) => rustix::fs::open(
                f.as_c_str(),
                OFlags::CREATE | OFlags::WRONLY | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o644),
            )
            .map(drop),
            Step::Bind { src, dst } => {
                rustix::mount::mount_bind_recursive(src.as_c_str(), dst.as_c_str())
            }
            Step::RemountRo { dst, flags } => {
                rustix::mount::mount_remount(dst.as_c_str(), *flags, c"")
            }
            Step::Proc(d) => rustix::mount::mount(
                c"proc",
                d.as_c_str(),
                c"proc",
                MountFlags::NOSUID | MountFlags::NODEV | MountFlags::NOEXEC,
                c"",
            ),
        };
        r.map_err(at(i))?;
        i += 1;
    }
    rustix::fs::mkdir(p.oldroot.as_c_str(), Mode::from_raw_mode(0o700)).map_err(at(i))?;
    rustix::process::pivot_root(p.base.as_c_str(), p.oldroot.as_c_str()).map_err(at(i + 1))?;
    // from here on the root has changed. A later failure leaves a root that can run the
    // program but does not confine it (the old root still attached, or the new one writable):
    // fatal when the layer is required, `Partial` (which satisfies no requirement) otherwise
    let after = |j: u32| move |e: Errno| (true, j, e);
    rustix::process::chdir(c"/").map_err(after(i + 2))?;
    rustix::mount::unmount(p.oldroot_abs.as_c_str(), UnmountFlags::DETACH).map_err(after(i + 3))?;
    rustix::fs::rmdir(p.oldroot_abs.as_c_str()).map_err(after(i + 4))?;
    rustix::mount::mount_remount(
        c"/",
        MountFlags::BIND | MountFlags::RDONLY | MountFlags::NOSUID | MountFlags::NODEV,
        c"",
    )
    .map_err(after(i + 5))?;
    Ok(())
}

/// What a failed mount set-up is reported as, and whether the child must end. With the layer
/// required every failure is fatal, before or after `pivot_root`: a root whose old root could
/// not be detached, or that could not be made read-only, is not the root that was required.
/// Best effort, the child goes on and the state says what it has (`Partial` after the pivot,
/// which the parent counts as satisfying nothing).
const fn mount_failure(required: bool, pivoted: bool) -> (LayerState, bool) {
    let state = if pivoted {
        LayerState::Partial
    } else {
        LayerState::Failed
    };
    (state, required)
}

/// The kernel's `struct sigaction` (not the C library's, whose layout differs).
#[repr(C)]
struct KernelSigaction {
    handler: usize,
    flags: libc::c_ulong,
    #[cfg(target_arch = "x86_64")]
    restorer: usize,
    mask: u64,
}

impl KernelSigaction {
    /// The default action: no handler, no flags, and no restorer to point anywhere.
    const DEFAULT: Self = Self {
        handler: 0,
        flags: 0,
        #[cfg(target_arch = "x86_64")]
        restorer: 0,
        mask: 0,
    };
    /// `SIG_IGN` as a handler.
    const IGNORE: usize = 1;
}

/// Gives every signal that has a handler its default action (what `execve` does), by the
/// system call itself: the C library's `sigaction` refuses the signals it keeps for itself,
/// and those have handlers too. The table of dispositions is the child's own copy (no
/// `CLONE_SIGHAND`). A signal that is ignored stays ignored, as across `execve`.
fn default_handled_signals() {
    for sig in 1..=64 as c_int {
        let mut old = KernelSigaction::DEFAULT;
        // SAFETY: rt_sigaction with no new action writes the current one to `old`, a
        // kernel sigaction on this stack, for a mask of 8 bytes.
        let r = unsafe {
            libc::syscall(
                libc::SYS_rt_sigaction,
                sig,
                std::ptr::null::<KernelSigaction>(),
                &raw mut old,
                size_of::<u64>(),
            )
        };
        if r < 0
            || old.handler == KernelSigaction::DEFAULT.handler
            || old.handler == KernelSigaction::IGNORE
        {
            continue;
        }
        let default = KernelSigaction::DEFAULT;
        // SAFETY: rt_sigaction reads the kernel sigaction on this stack, which has no
        // handler.
        unsafe {
            libc::syscall(
                libc::SYS_rt_sigaction,
                sig,
                &raw const default,
                std::ptr::null_mut::<KernelSigaction>(),
                size_of::<u64>(),
            );
        }
    }
}

fn child_main(p: &Plan, in_ns: bool) -> ! {
    let rep = p.report;
    let st = p.status;
    let mut pivoted = false;
    if in_ns {
        // our own uid and gid, mapped to themselves
        if let Err(e) = write_file(c"/proc/self/setgroups", b"deny")
            .and_then(|()| write_file(c"/proc/self/uid_map", &p.uid_map))
            .and_then(|()| write_file(c"/proc/self/gid_map", &p.gid_map))
        {
            report(
                rep,
                LayerReport::new(Layer::UserNs, LayerState::Failed, e.raw_os_error(), 0),
            );
            fail(st, Stage::IdMaps, e);
        }
    }
    // the kernel's first victim when memory runs out, before the parent (raising the value
    // needs no privilege; /proc is still the parent's here, the root not yet changed)
    let oom = write_file(c"/proc/self/oom_score_adj", b"1000");
    if in_ns {
        if p.steps.is_empty() {
            // no mount namespace asked for (or none made)
        } else {
            match mounts(p) {
                Ok(()) => {
                    pivoted = true;
                    report(rep, LayerReport::applied(Layer::MountNs, 0));
                }
                Err((piv, step, e)) => {
                    pivoted = piv;
                    let (state, fatal) = mount_failure(p.mount_required, piv);
                    report(
                        rep,
                        LayerReport::new(Layer::MountNs, state, e.raw_os_error(), step),
                    );
                    if fatal {
                        fail(st, Stage::Mounts, e);
                    }
                }
            }
        }
        if p.uts
            && let Err(e) = rustix::system::sethostname(b"tb-sandbox")
        {
            report(
                rep,
                LayerReport::new(Layer::UtsNs, LayerState::Partial, e.raw_os_error(), 0),
            );
        }
    }
    if let Err(e) = rustix::thread::set_no_new_privs(true) {
        report(
            rep,
            LayerReport::new(Layer::NoNewPrivs, LayerState::Failed, e.raw_os_error(), 0),
        );
        fail(st, Stage::NoNewPrivs, e);
    }
    report(rep, LayerReport::applied(Layer::NoNewPrivs, 0));

    // descriptors: first copies above 10 (sources may sit on 0..=5), then into place
    let mut high = [-1 as RawFd; 6];
    for (i, src) in p.fds.iter().enumerate() {
        let src = match src {
            Some(s) => *s,
            None => i as RawFd,
        };
        // SAFETY: F_DUPFD_CLOEXEC on a descriptor of this process; no memory involved.
        let h = unsafe { libc::fcntl(src, libc::F_DUPFD_CLOEXEC, 10) };
        if h < 0 {
            fail(st, Stage::Fds, last_errno());
        }
        if let Some(slot) = high.get_mut(i) {
            *slot = h;
        }
    }
    for (target, h) in high.iter().enumerate() {
        // SAFETY: dup2 between descriptors of this process; the target is cleared of
        // close-on-exec, as it must survive execve.
        if unsafe { libc::dup2(*h, target as c_int) } < 0 {
            fail(st, Stage::Fds, last_errno());
        }
    }
    // SAFETY: closes every descriptor above the six the program gets (the copies included).
    if unsafe { libc::close_range(6, u32::MAX, 0) } < 0 {
        report(
            FD_REPORT,
            LayerReport::new(Layer::CloseFds, LayerState::Failed, 0, 0),
        );
        fail(FD_STATUS, Stage::Fds, Errno::INVAL);
    }
    report(FD_REPORT, LayerReport::applied(Layer::CloseFds, 0));
    // Resource limits after the descriptors: the child starts with every descriptor of the
    // parent, and F_DUPFD above needs a free number below RLIMIT_NOFILE, which a parent with
    // more open descriptors than the limit (a server some time into its run) would not have.
    // A limit below descriptors already open is legal; here only 0..=5 are.
    let mut limits = oom;
    if let Some(nice) = p.nice {
        let param = libc::sched_param { sched_priority: 0 };
        // SAFETY: sched_setscheduler reads the sched_param on this stack; setpriority has no
        // memory arguments. Both act on this process (0) only.
        let r = unsafe {
            if libc::sched_setscheduler(0, libc::SCHED_BATCH, &raw const param) < 0 {
                -1
            } else {
                libc::syscall(libc::SYS_setpriority, libc::PRIO_PROCESS, 0, nice)
            }
        };
        if r < 0 {
            limits = limits.and(Err(last_errno()));
        }
    }
    for (res, lim) in &p.rlimits {
        limits = limits.and_then(|()| rustix::process::setrlimit(*res, *lim));
    }
    if let Err(e) = limits {
        report(
            FD_REPORT,
            LayerReport::new(Layer::Rlimits, LayerState::Failed, e.raw_os_error(), 0),
        );
        fail(FD_STATUS, Stage::Rlimits, e);
    }
    report(FD_REPORT, LayerReport::applied(Layer::Rlimits, 0));
    // The parent's handlers must not run here, in the parent's memory: every signal is
    // still blocked (the mask `clone_child` set), each one that has a handler gets its
    // default, as `execve` would give it, and only then is the mask emptied for the program.
    default_handled_signals();
    // SAFETY: plain signal-state calls on a valid empty set; no handlers are installed.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        // A stop of the parent's process group or control group (systemd's SIGTERM to the
        // whole unit, a terminal's SIGINT, a hangup's SIGHUP) reaches the program at the
        // moment it reaches the parent, which ends its workers in its own order (an encoder
        // codes what it holds and closes its stream). The program leaves these to it: they
        // are ignored, and stay so across execve; the parent kills it (`Child::kill`), or its
        // death signal ends it with the parent.
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::sigprocmask(
            libc::SIG_SETMASK,
            &raw const p.empty_sigset,
            std::ptr::null_mut(),
        );
    }
    let path = if pivoted { &p.exec_ns } else { &p.exec_plain };
    // SAFETY: path, argv and envp are NUL-terminated strings and null-terminated arrays the
    // parent built; they live in its memory, where its thread waits until this call has
    // given the child a memory of its own.
    unsafe { libc::execve(path.as_ptr(), p.argv_ptrs.as_ptr(), p.envp_ptrs.as_ptr()) };
    let e = Errno::from_raw_os_error(
        // SAFETY: reads this thread's errno.
        unsafe { *libc::__errno_location() },
    );
    fail(FD_STATUS, Stage::Exec, e)
}

// ---------------------------------------------------------------------------------------------
// The parent's handle

impl Child {
    /// The child's pid (in the parent's namespace).
    pub fn pid(&self) -> i32 {
        self.pid
    }

    /// The pidfd: readable once the child has exited.
    pub fn pidfd(&self) -> BorrowedFd<'_> {
        self.pidfd.as_fd()
    }

    /// The read end of the child's stderr, with [`Stderr::Pipe`] (non-blocking).
    pub fn stderr(&self) -> Option<BorrowedFd<'_>> {
        self.stderr.as_ref().map(AsFd::as_fd)
    }

    /// Whether the program runs in a PID namespace (under an init of its own).
    pub fn pid_ns(&self) -> bool {
        self.pid_ns
    }

    /// The confinement reported so far.
    pub fn confinement(&self) -> &Confinement {
        &self.confinement
    }

    /// Sends `SIGKILL` (through the pidfd: never another process that reused the pid). With a
    /// PID namespace this is its init, and the kernel kills everything in it.
    pub fn kill(&self) -> Result<(), Errno> {
        match rustix::process::pidfd_send_signal(&self.pidfd, rustix::process::Signal::KILL) {
            Err(Errno::SRCH) => Ok(()),
            r => r,
        }
    }

    /// Reads the report records available now. Returns true once the pipe is closed (the
    /// report is complete).
    pub fn read_reports(&mut self) -> bool {
        let Some(fd) = &self.report else {
            return true;
        };
        let mut buf = [0u8; RECORD * 8];
        loop {
            match rustix::io::read(fd, &mut buf) {
                Ok(0) => {
                    self.report = None;
                    return true;
                }
                Ok(n) => {
                    self.report_buf
                        .extend_from_slice(buf.get(..n).unwrap_or_default());
                    while self.report_buf.len() >= RECORD {
                        let mut r = [0u8; RECORD];
                        r.copy_from_slice(self.report_buf.get(..RECORD).unwrap_or(&[0; RECORD]));
                        self.report_buf.drain(..RECORD);
                        self.records += 1;
                        match parse_layer(&r) {
                            Ok(l) if self.records <= MAX_RECORDS => self.confinement.set(l),
                            _ => {
                                tracing::warn!(
                                    "sandbox: malformed or excess report record ignored"
                                );
                            }
                        }
                    }
                }
                Err(Errno::INTR) => {}
                Err(_) => return false,
            }
        }
    }

    /// Waits until the report is complete (the program closed the pipe after
    /// [`crate::child::Entered::lock_down`]) or `timeout` passed. Returns whether it is.
    pub fn finish_reports(&mut self, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        loop {
            if self.read_reports() {
                return true;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            let Some(fd) = &self.report else { return true };
            let mut pfd = [rustix::event::PollFd::new(fd, rustix::event::PollFlags::IN)];
            let ts = rustix::time::Timespec {
                tv_sec: left.as_secs() as i64,
                tv_nsec: i64::from(left.subsec_nanos()),
            };
            let _ = rustix::event::poll(&mut pfd, Some(&ts));
        }
    }

    /// The exit, if the child has exited (reaps it).
    pub fn try_wait(&mut self) -> Result<Option<Exit>, Errno> {
        self.wait_with(WaitIdOptions::EXITED | WaitIdOptions::NOHANG)
    }

    /// Waits for the exit.
    pub fn wait(&mut self) -> Result<Exit, Errno> {
        loop {
            match self.wait_with(WaitIdOptions::EXITED) {
                Ok(Some(e)) => return Ok(e),
                Ok(None) | Err(Errno::INTR) => {}
                Err(e) => return Err(e),
            }
        }
    }

    fn wait_with(&mut self, opts: WaitIdOptions) -> Result<Option<Exit>, Errno> {
        if let Some(e) = self.exit {
            return Ok(Some(e));
        }
        let Some(st) =
            rustix::process::waitid(rustix::process::WaitId::PidFd(self.pidfd.as_fd()), opts)?
        else {
            return Ok(None);
        };
        let own = if let Some(s) = st.terminating_signal() {
            ExitStatus::Signaled(s)
        } else {
            ExitStatus::Exited(st.exit_status().unwrap_or(0))
        };
        self.read_reports();
        // the status pipe: a set-up failure, or the program's end as its init saw it
        let mut exit = Exit {
            status: own,
            setup_failed: None,
        };
        let mut buf = [0u8; RECORD * 4];
        let mut got = Vec::new();
        while let Ok(n) = rustix::io::read(&self.status, &mut buf) {
            if n == 0 || got.len() > RECORD * 4 {
                break;
            }
            got.extend_from_slice(buf.get(..n).unwrap_or_default());
        }
        for r in got.as_chunks::<RECORD>().0 {
            match parse_status(r) {
                Ok(Status::SetupFailed { stage, errno }) => {
                    exit.setup_failed = Some((stage, errno))
                }
                Ok(Status::Exited(c)) if self.pid_ns => exit.status = ExitStatus::Exited(c),
                Ok(Status::Signaled(s)) if self.pid_ns => exit.status = ExitStatus::Signaled(s),
                _ => tracing::warn!("sandbox: unexpected status record ignored"),
            }
        }
        self.exit = Some(exit);
        Ok(Some(exit))
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.exit.is_none() {
            let _ = self.kill();
            let _ = self.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A failure after `pivot_root` ends a child whose mount namespace is required, as one
    /// before it does; only a best-effort child goes on, and it is reported for what it is.
    #[test]
    fn the_strict_policy_requires_every_layer() {
        let strict = StrictPolicy::new();
        let required = strict.policy().required();
        for l in Layer::ALL {
            // (the death signal and the dumpable flag have no failure mode a policy chooses)
            if !matches!(l, Layer::DeathSignal | Layer::NotDumpable) {
                assert!(required.contains(&l), "{l:?} not required");
            }
        }
        // what can be changed does not touch a requirement
        let mut p = StrictPolicy::new();
        p.ro_paths_mut().push(PathBuf::from("/run/opengl-driver"));
        p.devices_mut().push(PathBuf::from("/dev/null"));
        p.rlimits_mut().address_space = None;
        p.set_stderr(Stderr::Null);
        assert_eq!(p.policy().required(), required);
        // the explicit best-effort policy requires none of the layers a kernel may lack
        let weak = Policy::best_effort().required();
        for l in [Layer::UserNs, Layer::MountNs, Layer::PidNs, Layer::Landlock] {
            assert!(!weak.contains(&l));
        }
    }

    #[test]
    fn any_mount_failure_is_fatal_when_the_layer_is_required() {
        assert_eq!(mount_failure(true, false), (LayerState::Failed, true));
        assert_eq!(mount_failure(true, true), (LayerState::Partial, true));
        assert_eq!(mount_failure(false, false), (LayerState::Failed, false));
        assert_eq!(mount_failure(false, true), (LayerState::Partial, false));
    }
}
