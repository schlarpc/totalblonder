//! Supervised threads: no thread of the server ends unnoticed.
//!
//! A thread that panics, or returns before it was told to stop, used to leave the process
//! running without its function: no video on any channel with a dead hub, no tables, a
//! modulator nobody watches. The service manager restarts a process that exits, so the rule
//! is: a thread the server cannot run without ends the process ([`Crew::spawn`]), and a
//! thread that serves one input or the modulator is started again in place
//! ([`Crew::respawn`]), so that what stops one input does not take the others off air.
//!
//! Every thread is started through a [`Crew`] with the flag that tells it to stop. The flag
//! is what makes an end expected: a thread that ends while its flag is clear has fallen,
//! however it ended. That is observed by a guard that lives on the thread's own stack, so a
//! panic, an early `return` and an error path are the same case and none can be missed.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The first and the longest wait before a thread is started again.
const BACKOFF: (Duration, Duration) = (Duration::from_millis(250), Duration::from_secs(30));
/// A run this long was a working one: the next wait is the first again.
const SETTLED: Duration = Duration::from_secs(60);

/// The threads of one run of the server.
#[derive(Debug, Clone, Default)]
pub struct Crew {
    fallen: Arc<Mutex<Option<String>>>,
}

/// On a thread's stack: records the thread as fallen if it ends while its stop flag is clear.
struct Watch {
    name: String,
    stop: Arc<AtomicBool>,
    fallen: Arc<Mutex<Option<String>>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        if self.stop.load(Ordering::Relaxed) {
            return;
        }
        let why = if std::thread::panicking() {
            "panicked"
        } else {
            "ended"
        };
        tracing::error!(thread = self.name, "a thread the server needs has {why}");
        // A poisoned lock still holds the name of the first to fall.
        let mut f = self.fallen.lock().unwrap_or_else(|e| e.into_inner());
        f.get_or_insert_with(|| self.name.clone());
    }
}

/// The CPUs that take the card's interrupts, as the kernel routed them when first asked
/// (read once): the threads that keep the stream's time stay off them
/// ([`Crew::spawn_timely`]), and the HTTP server's threads keep to them ([`keep_beside`]).
pub fn card_cpus() -> &'static [u32] {
    static CARD: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    CARD.get_or_init(|| {
        let cpus = tb_sandbox::sched::irq_cpus(&["nvidia", "amdgpu"]);
        if !cpus.is_empty() {
            tracing::info!(
                ?cpus,
                "the threads that keep the stream's time stay off the CPUs that take the card's \
                 interrupts; the HTTP server's threads keep to them"
            );
        }
        cpus
    })
}

/// The CPUs a thread of the HTTP server (`crate::http`) is kept off when the card's are
/// `card`: every other, so that it runs only where the threads that keep the stream's time
/// do not ([`Crew::spawn_timely`] keeps those off `card`). None when `card` is empty (no card,
/// or its interrupts are not read): the thread runs anywhere, at the default policy, below
/// every `SCHED_FIFO` thread.
pub fn beside(card: &[u32]) -> Vec<u32> {
    if card.is_empty() {
        return Vec::new();
    }
    (0..1024).filter(|c| !card.contains(c)).collect()
}

/// Keeps the calling thread, one of the HTTP server's, off the CPUs the threads that keep
/// the stream's time use ([`beside`]). Its threads are at the default policy. Where that would
/// leave it no CPU it stays as it was (`tb_sandbox::sched::keep_off`).
pub fn keep_beside() {
    if let Err(e) = tb_sandbox::sched::keep_off(&beside(card_cpus())) {
        tracing::debug!("http thread: sched_setaffinity: {e}");
    }
}

/// A thread that keeps the stream's time was refused real-time scheduling
/// ([`Crew::spawn_timely`]): the watcher says so with late datagrams.
pub static NOT_REALTIME: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Crew {
    /// Starts a thread the server cannot run without. If it ends, by panic or by returning,
    /// while `stop` is clear, [`Crew::fallen`] names it and the server stops.
    pub fn spawn<T: Send + 'static>(
        &self,
        name: String,
        stop: &Arc<AtomicBool>,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<JoinHandle<T>> {
        let watch = Watch {
            name: name.clone(),
            stop: stop.clone(),
            fallen: self.fallen.clone(),
        };
        std::thread::Builder::new().name(name).spawn(move || {
            // Dropped after `f` has returned or unwound.
            let _watch = watch;
            f()
        })
    }

    /// [`Crew::spawn`] for a thread that must run when its time comes whatever the decoders
    /// and the rest of the machine are doing (the sender, the muxes, the video hub, audio):
    /// it asks for `SCHED_FIFO` at `priority`. Where the process may not (no `LimitRTPRIO`),
    /// the thread runs under the default policy as before and the server says so once.
    pub fn spawn_timely<T: Send + 'static>(
        &self,
        name: String,
        priority: u8,
        stop: &Arc<AtomicBool>,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> std::io::Result<JoinHandle<T>> {
        let label = name.clone();
        self.spawn(name, stop, move || {
            static SAID: std::sync::Once = std::sync::Once::new();
            match tb_sandbox::sched::fifo(priority) {
                Ok(()) => tracing::debug!(thread = label, priority, "SCHED_FIFO"),
                Err(e) => SAID.call_once(|| {
                    NOT_REALTIME.store(true, std::sync::atomic::Ordering::Relaxed);
                    tracing::warn!(
                        thread = label,
                        "no real-time scheduling for the threads that keep the stream's time \
                         ({e}): under load from the decoders they will wake late (systemd: \
                         LimitRTPRIO=50)"
                    );
                }),
            }
            // Not on the CPU that takes the card's interrupts: a thread there is stopped
            // for each of them, and the scheduler puts a thread the card wakes on that very
            // CPU. On nixark (2026-12-02, 64 programs, the card's one interrupt on CPU 3,
            // 64 decoders on the card) the video hub's tick took 1.5 to 2 ms more of its
            // 12.9 ms whenever it ran there, and most of the ticks that ended late had. The
            // routing is read once at the start; one changed later (irqbalance) is not
            // followed.
            let card = card_cpus();
            if let Err(e) = tb_sandbox::sched::keep_off(card) {
                tracing::debug!(thread = label, "sched_setaffinity: {e}");
            }
            f()
        })
    }

    /// Starts a thread that serves one part of the server (an input, the modulator): `run`
    /// is called again, after a wait that doubles up to 30 s, each time it panics or returns
    /// while `stop` is clear. `run` builds what it needs anew on each call.
    pub fn respawn(
        &self,
        name: String,
        stop: &Arc<AtomicBool>,
        mut run: impl FnMut() + Send + 'static,
    ) -> std::io::Result<JoinHandle<()>> {
        let flag = stop.clone();
        let stop = stop.clone();
        let label = name.clone();
        // The loop itself has nothing that can fail; should it ever end early all the same,
        // that ends the server like any other thread.
        self.spawn(name, &flag, move || {
            let mut wait = BACKOFF.0;
            while !stop.load(Ordering::Relaxed) {
                let started = Instant::now();
                // What `run` owned is dropped by the unwinding; what it shares is behind
                // locks and counters that tolerate a writer that stopped halfway.
                let panicked = catch_unwind(AssertUnwindSafe(&mut run)).is_err();
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                if started.elapsed() >= SETTLED {
                    wait = BACKOFF.0;
                }
                tracing::error!(
                    thread = label,
                    panicked,
                    wait_ms = wait.as_millis() as u64,
                    "thread ended; it is started again"
                );
                let until = Instant::now() + wait;
                while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                wait = (wait * 2).min(BACKOFF.1);
            }
        })
    }

    /// The first thread that ended while it was needed.
    pub fn fallen(&self) -> Option<String> {
        self.fallen
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for(mut done: impl FnMut() -> bool) -> bool {
        let until = Instant::now() + Duration::from_secs(5);
        while Instant::now() < until {
            if done() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// The HTTP server's threads go where the timely ones do not: on the card's interrupt
    /// CPUs only, and anywhere when there are none.
    #[test]
    fn the_http_threads_keep_beside_the_timely_ones() {
        assert!(beside(&[]).is_empty());
        let off = beside(&[3]);
        assert!(!off.contains(&3) && off.contains(&0) && off.contains(&4) && off.len() == 1023);
    }

    #[test]
    fn a_panic_is_a_fall() {
        let (crew, stop) = (Crew::default(), Arc::new(AtomicBool::new(false)));
        let t = crew
            .spawn("hub".into(), &stop, || panic!("boom"))
            .expect("spawn");
        assert!(t.join().is_err());
        assert_eq!(crew.fallen().as_deref(), Some("hub"));
    }

    #[test]
    fn an_early_return_is_a_fall_and_the_first_one_is_named() {
        let (crew, stop) = (Crew::default(), Arc::new(AtomicBool::new(false)));
        crew.spawn("audio".into(), &stop, || ())
            .expect("spawn")
            .join()
            .expect("join");
        crew.spawn("tables".into(), &stop, || ())
            .expect("spawn")
            .join()
            .expect("join");
        assert_eq!(crew.fallen().as_deref(), Some("audio"));
    }

    #[test]
    fn an_end_after_stop_is_not_a_fall() {
        let (crew, stop) = (Crew::default(), Arc::new(AtomicBool::new(false)));
        let s = stop.clone();
        let t = crew
            .spawn("mux".into(), &stop, move || {
                while !s.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
            .expect("spawn");
        stop.store(true, Ordering::Relaxed);
        t.join().expect("join");
        assert_eq!(crew.fallen(), None);
    }

    #[test]
    fn a_respawned_thread_runs_again_after_a_panic_and_after_a_return() {
        let (crew, stop) = (Crew::default(), Arc::new(AtomicBool::new(false)));
        let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let r = runs.clone();
        let t = crew
            .respawn("in-a".into(), &stop, move || {
                if r.fetch_add(1, Ordering::Relaxed) == 0 {
                    panic!("first run");
                }
            })
            .expect("spawn");
        assert!(wait_for(|| runs.load(Ordering::Relaxed) >= 3));
        stop.store(true, Ordering::Relaxed);
        t.join().expect("join");
        assert_eq!(crew.fallen(), None);
    }
}
