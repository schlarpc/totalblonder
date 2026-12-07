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

/// The time one thread has waited for a CPU while it was ready to run (the kernel's
/// `run_delay`, the second field of its `schedstat`): a wake from a sleep or from a wait in
/// a driver that the thread was not run for at once, and a CPU taken from it, are in it; a
/// sleep, a wait in a driver and the time it ran are not. Of the thread that made it.
#[derive(Debug)]
pub struct Waited(Option<std::fs::File>);

impl Waited {
    /// For the calling thread (nothing to read where the kernel does not count it, or
    /// `/proc` cannot be read).
    pub fn this_thread() -> Self {
        Waited(std::fs::File::open("/proc/thread-self/schedstat").ok())
    }

    /// The time waited so far (one read of the open file).
    pub fn now(&self) -> Option<std::time::Duration> {
        use std::os::unix::fs::FileExt;
        let f = self.0.as_ref()?;
        let mut buf = [0u8; 96];
        let n = f.read_at(&mut buf, 0).ok()?;
        let text = std::str::from_utf8(buf.get(..n)?).ok()?;
        let ns: u64 = text.split_ascii_whitespace().nth(1)?.parse().ok()?;
        Some(std::time::Duration::from_nanos(ns))
    }
}

/// The CPUs that take the interrupts of the devices whose handler is one of `handlers` (the
/// names in the last column of `/proc/interrupts`: `nvidia`, `amdgpu`), as the kernel routes
/// them now. Empty when there is none, or `/proc/irq` cannot be read.
pub fn irq_cpus(handlers: &[&str]) -> Vec<u32> {
    let mut cpus = Vec::new();
    let Ok(dir) = std::fs::read_dir("/proc/irq") else {
        return cpus;
    };
    for irq in dir.flatten().map(|e| e.path()) {
        if !handlers.iter().any(|h| irq.join(h).is_dir()) {
            continue;
        }
        let Ok(list) = std::fs::read_to_string(irq.join("effective_affinity_list")) else {
            continue;
        };
        for c in cpu_list(&list) {
            if !cpus.contains(&c) {
                cpus.push(c);
            }
        }
    }
    cpus.sort_unstable();
    cpus
}

/// The CPUs of a kernel CPU list (`0-2,7`).
fn cpu_list(s: &str) -> Vec<u32> {
    let mut v = Vec::new();
    for part in s.trim().split(',').filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        if let (Ok(a), Ok(b)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>())
            && a <= b
            && b < libc::CPU_SETSIZE as u32
        {
            v.extend(a..=b);
        }
    }
    v
}

/// Takes `cpus` out of the CPUs the calling thread may run on. Threads it starts afterwards
/// inherit that. Returns whether anything changed; the thread is left as it was when the
/// rest would be no CPU at all.
///
/// For a thread with a deadline next to a device that interrupts often: on the CPU that
/// takes the interrupts the thread is stopped for each one, and the scheduler puts a thread
/// that the interrupt wakes on that very CPU.
pub fn keep_off(cpus: &[u32]) -> io::Result<bool> {
    // SAFETY: an all-zero cpu_set_t is the empty set; sched_getaffinity writes the one on
    // this stack, for the calling thread (0).
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: as above.
    let r = unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &raw mut set) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut changed = false;
    for &c in cpus {
        let c = c as usize;
        // SAFETY: CPU_ISSET and CPU_CLR read and write the set on this stack; `c` is below
        // CPU_SETSIZE.
        if c < libc::CPU_SETSIZE as usize && unsafe { libc::CPU_ISSET(c, &set) } {
            // SAFETY: as above.
            unsafe { libc::CPU_CLR(c, &mut set) };
            changed = true;
        }
    }
    // SAFETY: CPU_COUNT reads the set on this stack.
    if !changed || unsafe { libc::CPU_COUNT(&set) } == 0 {
        return Ok(false);
    }
    // SAFETY: sched_setaffinity reads the set on this stack, for the calling thread (0).
    let r = unsafe { libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &raw const set) };
    if r < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waited_is_read_and_moves_only_forward() {
        let w = Waited::this_thread();
        let Some(a) = w.now() else {
            // (a kernel without the count: nothing to read, and nothing is made up)
            return;
        };
        std::thread::yield_now();
        assert!(w.now().is_some_and(|b| b >= a));
    }

    #[test]
    fn cpu_lists() {
        assert_eq!(cpu_list("3\n"), [3]);
        assert_eq!(cpu_list("0-2,7"), [0, 1, 2, 7]);
        assert!(cpu_list("").is_empty());
        assert!(cpu_list("x,5-1").is_empty());
    }

    #[test]
    fn a_thread_is_kept_off_a_cpu_but_not_off_all() {
        std::thread::spawn(|| {
            // SAFETY: an all-zero cpu_set_t is the empty set; the calls read and write it.
            let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
            // SAFETY: as above.
            unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &raw mut set) };
            let all: Vec<u32> = (0..libc::CPU_SETSIZE as u32)
                // SAFETY: as above.
                .filter(|&c| unsafe { libc::CPU_ISSET(c as usize, &set) })
                .collect();
            // every CPU it has: nothing changes
            assert!(!keep_off(&all).unwrap());
            if all.len() > 1 {
                assert!(keep_off(&all[..1]).unwrap());
                // SAFETY: as above.
                unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &raw mut set) };
                // SAFETY: as above.
                assert!(!unsafe { libc::CPU_ISSET(all[0] as usize, &set) });
                assert!(!keep_off(&all[..1]).unwrap());
            }
        })
        .join()
        .unwrap();
    }
}
