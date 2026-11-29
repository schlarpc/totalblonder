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
