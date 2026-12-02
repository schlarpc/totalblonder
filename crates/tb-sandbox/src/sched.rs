//! Scheduling of the calling thread: the other direction from a child's ([`crate::Priority`]).
//!
//! A server that sends a stream at a constant rate has a few threads that must run when their
//! time comes, whatever else the machine is doing: the one that sends the datagrams, the ones
//! that fill them, the one that makes the pictures. Their work is short and they sleep between
//! turns. The decoders next to them (the confined children) take whole cores for as long as
//! they are given them. Under the default policy a thread that wakes waits its turn behind the
//! ones that run; with every core busy that wait is milliseconds, which the stream shows as
//! lost datagrams. `SCHED_FIFO` takes these threads out of that queue.

use std::io;

/// Puts the calling thread in the `SCHED_FIFO` class at `priority` (1 to 99; a higher one
/// runs first). An unprivileged process may do this up to its `RLIMIT_RTPRIO` (systemd:
/// `LimitRTPRIO=`); without that the error is `EPERM` and the thread stays as it was.
///
/// Threads and processes the thread starts afterwards do not inherit the class
/// (`SCHED_RESET_ON_FORK`): the driver's helper threads and the decoder children stay ordinary.
///
/// Only for threads that sleep between short turns: a `SCHED_FIFO` thread that never sleeps
/// takes its core from every ordinary thread (the kernel's real-time throttle, 95 % by
/// default, is all that then remains for them).
pub fn fifo(priority: u8) -> io::Result<()> {
    let param = libc::sched_param {
        sched_priority: libc::c_int::from(priority.clamp(1, 99)),
    };
    // SAFETY: sched_setscheduler reads the sched_param on this stack and acts on the calling
    // thread (0) only.
    let r = unsafe {
        libc::sched_setscheduler(
            0,
            libc::SCHED_FIFO | libc::SCHED_RESET_ON_FORK,
            &raw const param,
        )
    };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The scheduling class of the calling thread is `SCHED_FIFO`.
pub fn is_fifo() -> bool {
    // SAFETY: sched_getscheduler has no memory arguments.
    let r = unsafe { libc::sched_getscheduler(0) };
    r >= 0 && (r & !libc::SCHED_RESET_ON_FORK) == libc::SCHED_FIFO
}

/// What the calling thread has used since it began: for telling, of a stretch of time that
/// was too long, whether the thread worked through it, waited in it, or was not run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ThreadUse {
    /// Time on a CPU. On a virtual machine with steal-time accounting the time its host took
    /// from the virtual CPU is not in it.
    pub cpu: std::time::Duration,
    /// Times the thread gave its CPU up (a sleep, a lock, a wait in a driver).
    pub voluntary: u64,
    /// Times the CPU was taken from it.
    pub involuntary: u64,
    /// Page faults served without the disk.
    pub minor_faults: u64,
    /// Page faults served from the disk.
    pub major_faults: u64,
    /// The CPU the thread is on.
    pub on: u32,
}

impl ThreadUse {
    /// Of the calling thread, now (three system calls, about a microsecond).
    pub fn now() -> Self {
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: clock_gettime writes the timespec on this stack.
        let r = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &raw mut ts) };
        let cpu = if r == 0 {
            std::time::Duration::new(
                ts.tv_sec.max(0) as u64,
                ts.tv_nsec.clamp(0, 999_999_999) as u32,
            )
        } else {
            std::time::Duration::ZERO
        };
        // SAFETY: an all-zero rusage is a valid one, and getrusage writes the one on this stack.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let r = unsafe { libc::getrusage(libc::RUSAGE_THREAD, &raw mut ru) };
        if r != 0 {
            // SAFETY: as above.
            ru = unsafe { std::mem::zeroed() };
        }
        // SAFETY: sched_getcpu has no arguments.
        let on = unsafe { libc::sched_getcpu() };
        ThreadUse {
            cpu,
            voluntary: ru.ru_nvcsw.max(0) as u64,
            involuntary: ru.ru_nivcsw.max(0) as u64,
            minor_faults: ru.ru_minflt.max(0) as u64,
            major_faults: ru.ru_majflt.max(0) as u64,
            on: on.max(0) as u32,
        }
    }
}
