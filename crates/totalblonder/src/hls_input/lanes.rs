//! Bounded lanes from the fetch threads of a session to its merger.
//!
//! Each playlist of a session has a lane: a queue with a budget in bytes. [`LaneTx::push`]
//! waits while the lane is over its budget, so a fetch thread goes no faster than the
//! merger takes what it fetched, and what waits between them is bounded whatever the origin
//! sends and however fast. (One channel without a bound held everything the fetch threads
//! could download.) The merger takes from each lane by itself ([`LanesRx::pop`]), so it can
//! leave one playlist's packets where they are while it takes another's, and a playlist
//! that runs ahead cannot crowd out the others.
//!
//! An item that is larger than the whole budget is accepted when its lane is empty: a lane
//! always takes one item, so a push cannot wait forever on its own size.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;

/// What an item counts against a lane's budget.
pub(super) trait Weigh {
    /// Its bytes, with something for the item itself: an item of no bytes still has a
    /// weight, so a budget also bounds how many items a lane holds.
    fn weight(&self) -> usize;
}

struct Lane<T> {
    items: VecDeque<(T, usize)>,
    weight: usize,
    /// Whether its sender still exists.
    open: bool,
}

struct State<T> {
    lanes: Vec<Lane<T>>,
    /// Pushes and closings so far, so that a receiver knows whether anything happened
    /// since it last looked.
    events: u64,
    /// The receiver is gone.
    closed: bool,
}

struct Shared<T> {
    state: Mutex<State<T>>,
    budget: usize,
    /// Something was pushed, or a sender went away.
    pushed: Condvar,
    /// Something was taken, or the receiver went away.
    taken: Condvar,
}

impl<T> Shared<T> {
    /// The state. (A thread that panicked while holding the lock left it consistent: every
    /// change under it is completed before anything that could fail.)
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The sending end of one lane.
pub(super) struct LaneTx<T> {
    shared: Arc<Shared<T>>,
    lane: usize,
}

/// The receiving end of every lane.
pub(super) struct LanesRx<T> {
    shared: Arc<Shared<T>>,
    seen: u64,
}

/// `n` lanes of `budget` bytes each: their senders, in order, and the receiver.
pub(super) fn lanes<T>(n: usize, budget: usize) -> (Vec<LaneTx<T>>, LanesRx<T>) {
    let lane = || Lane {
        items: VecDeque::new(),
        weight: 0,
        open: true,
    };
    let shared = Arc::new(Shared {
        state: Mutex::new(State {
            lanes: (0..n).map(|_| lane()).collect(),
            events: 0,
            closed: false,
        }),
        budget,
        pushed: Condvar::new(),
        taken: Condvar::new(),
    });
    let tx = (0..n)
        .map(|lane| LaneTx {
            shared: shared.clone(),
            lane,
        })
        .collect();
    (tx, LanesRx { shared, seen: 0 })
}

impl<T: Weigh> LaneTx<T> {
    /// Puts `item` in the lane, waiting while the lane is over its budget. `false` when it
    /// was not put: the receiver is gone, or `stop` was set while waiting.
    pub(super) fn push(&self, item: T, stop: &AtomicBool) -> bool {
        let w = item.weight().max(1);
        let mut st = self.shared.lock();
        loop {
            if st.closed || stop.load(Ordering::Relaxed) {
                return false;
            }
            let Some(lane) = st.lanes.get_mut(self.lane) else {
                return false;
            };
            if lane.items.is_empty() || lane.weight.saturating_add(w) <= self.shared.budget {
                lane.items.push_back((item, w));
                lane.weight = lane.weight.saturating_add(w);
                st.events += 1;
                self.shared.pushed.notify_all();
                return true;
            }
            // (with a timeout, to see `stop`)
            st = self
                .shared
                .taken
                .wait_timeout(st, Duration::from_millis(50))
                .map_or_else(|e| e.into_inner().0, |r| r.0);
        }
    }
}

impl<T> Drop for LaneTx<T> {
    fn drop(&mut self) {
        let mut st = self.shared.lock();
        if let Some(lane) = st.lanes.get_mut(self.lane) {
            lane.open = false;
        }
        st.events += 1;
        self.shared.pushed.notify_all();
    }
}

impl<T> LanesRx<T> {
    /// The oldest item of `lane`, if it has one.
    pub(super) fn pop(&mut self, lane: usize) -> Option<T> {
        let mut st = self.shared.lock();
        let l = st.lanes.get_mut(lane)?;
        let (item, w) = l.items.pop_front()?;
        l.weight = l.weight.saturating_sub(w);
        self.shared.taken.notify_all();
        Some(item)
    }

    /// Waits until something is pushed or a sender goes away, at most `d`; at once when
    /// that happened since the last wait.
    pub(super) fn wait(&mut self, d: Duration) {
        let mut st = self.shared.lock();
        if st.events == self.seen {
            st = self
                .shared
                .pushed
                .wait_timeout(st, d)
                .map_or_else(|e| e.into_inner().0, |r| r.0);
        }
        self.seen = st.events;
    }

    /// Whether every sender is gone and every lane is empty: nothing will come any more.
    pub(super) fn finished(&self) -> bool {
        let st = self.shared.lock();
        st.lanes.iter().all(|l| !l.open && l.items.is_empty())
    }

    /// The weight waiting in `lane`.
    #[cfg(test)]
    pub(super) fn waiting(&self, lane: usize) -> usize {
        self.shared.lock().lanes[lane].weight
    }
}

impl<T> Drop for LanesRx<T> {
    fn drop(&mut self) {
        let mut st = self.shared.lock();
        st.closed = true;
        for l in &mut st.lanes {
            l.items.clear();
            l.weight = 0;
        }
        self.shared.taken.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    impl Weigh for Vec<u8> {
        fn weight(&self) -> usize {
            self.len()
        }
    }

    fn never() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(false))
    }

    /// A sender that outruns the receiver waits: a lane never holds more than its budget
    /// (or one item).
    #[test]
    fn a_full_lane_makes_the_sender_wait() {
        let (mut tx, mut rx) = lanes::<Vec<u8>>(2, 1000);
        let (b, a) = (tx.pop().unwrap(), tx.pop().unwrap());
        let stop = never();
        let pushed = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (n, halt) = (pushed.clone(), stop.clone());
        let sender = std::thread::spawn(move || {
            for _ in 0..100 {
                if !a.push(vec![0u8; 300], &halt) {
                    return;
                }
                n.fetch_add(1, Ordering::SeqCst);
            }
        });
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(
            pushed.load(Ordering::SeqCst),
            3,
            "900 of 1000: a fourth does not fit"
        );
        assert_eq!(rx.waiting(0), 900);
        // the other lane has its own budget and is not held up
        assert!(b.push(vec![0u8; 1000], &stop));
        assert_eq!(rx.waiting(1), 1000);
        // each one taken lets one more in
        for k in 4..=20 {
            assert_eq!(rx.pop(0).map(|v| v.len()), Some(300));
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(pushed.load(Ordering::SeqCst), k);
            assert!(rx.waiting(0) <= 1000);
        }
        // the receiver going away lets the sender go
        drop(rx);
        sender.join().unwrap();
        assert!(pushed.load(Ordering::SeqCst) < 100);
        assert!(!b.push(vec![1], &stop));
    }

    /// An item larger than the budget goes in when the lane is empty, alone.
    #[test]
    fn a_lane_always_takes_one_item() {
        let (tx, mut rx) = lanes::<Vec<u8>>(1, 10);
        let stop = never();
        assert!(tx[0].push(vec![0u8; 1_000_000], &stop));
        let halt = stop.clone();
        let t = Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            halt.store(true, Ordering::SeqCst);
        });
        assert!(!tx[0].push(vec![0u8; 1], &stop), "waits, until the stop");
        assert!(t.elapsed() >= Duration::from_millis(100));
        assert_eq!(rx.pop(0).map(|v| v.len()), Some(1_000_000));
        assert_eq!(rx.pop(0), None);
        // an item of no bytes still has a weight
        stop.store(false, Ordering::SeqCst);
        for _ in 0..10 {
            assert!(tx[0].push(Vec::new(), &stop));
        }
        assert_eq!(rx.waiting(0), 10);
    }

    #[test]
    fn waiting_and_finishing() {
        let (mut tx, mut rx) = lanes::<Vec<u8>>(2, 100);
        let stop = never();
        let t = Instant::now();
        rx.wait(Duration::from_millis(100));
        assert!(t.elapsed() >= Duration::from_millis(90), "nothing happened");
        assert!(tx[1].push(vec![1, 2, 3], &stop));
        let t = Instant::now();
        rx.wait(Duration::from_secs(5));
        assert!(
            t.elapsed() < Duration::from_secs(1),
            "a push since the last wait"
        );
        assert!(!rx.finished());
        tx.pop();
        assert!(!rx.finished(), "an item is left");
        assert_eq!(rx.pop(1), Some(vec![1, 2, 3]));
        assert!(!rx.finished(), "a sender is left");
        tx.pop();
        let t = Instant::now();
        rx.wait(Duration::from_secs(5));
        assert!(t.elapsed() < Duration::from_secs(1), "a sender went away");
        assert!(rx.finished());
        assert_eq!(rx.pop(7), None, "no such lane");
    }
}
