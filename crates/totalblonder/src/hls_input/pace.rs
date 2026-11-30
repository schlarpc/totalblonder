//! When a packet of an HLS session is due, and how much the merger holds until then.
//!
//! A packet's time stamp is the origin's: any `i64` in any timescale, so the distance from
//! one packet to the next may be nothing, negative, centuries or (as a float) not a number.
//! [`Timeline`] turns a packet's time into a [`Due`] without an operation that can panic:
//! the distance from now is a float that is classified first, and only a distance within
//! [`HORIZON`] becomes a `Duration` (through [`tb_hls::units::Seconds`]) and is added to
//! the clock with a checked add. A packet due beyond the horizon is not held: it is a
//! jump in the time stamps, and it ends the session.
//!
//! What the merger holds is bounded in time and in bytes ([`Held`]): it takes packets from a
//! playlist's lane only while the last one it took from that lane is due within [`WINDOW`]
//! and that lane's held packets weigh less than [`HELD_BUDGET`]. Otherwise the packets stay
//! in the lane, the lane fills, and the fetch thread waits (`super::lanes`). So fetching
//! runs at the pace of the playout, a window ahead of it.

use std::time::{Duration, Instant};

use tb_hls::units::Seconds;

/// How far ahead of the clock the merger takes packets from a lane.
pub(super) const WINDOW: Duration = Duration::from_secs(2);

/// A packet due further ahead than this is a jump in the time stamps.
pub(super) const HORIZON: Duration = Duration::from_secs(60);

/// The most a lane's held packets weigh before the merger leaves the rest in the lane.
pub(super) const HELD_BUDGET: usize = 16 << 20;

/// The first packet of a session is due this long after it arrives.
const START: Duration = Duration::from_millis(500);

/// A scheduled packet this far past its air time is not shown, seconds.
const LATE: f64 = 0.5;

/// When a packet is due.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Due {
    /// At this time, at most [`HORIZON`] from now.
    At(Instant),
    /// Scheduled, and its air time is past: it is dropped.
    Late,
    /// Beyond the horizon by the clock, or at no time at all: seconds from now as computed.
    Beyond(f64),
    /// A live session's packet that came this many seconds too late to be handed on ahead of
    /// its time: the origin has fallen behind the session's clock, and what the session
    /// started ahead by is used up.
    Starved(f64),
}

/// A live session's packet that is taken with less than this to its time means the session
/// has nothing in hand, seconds. While it has, packets are taken [`WINDOW`] ahead, and a
/// segment that takes long to fetch is still ahead of its time; one that comes this close
/// can no longer be handed on ahead of its time (`LEAD`, the same 0.3 s), its pictures come
/// out of the decoder with that much less to spare, and from there every segment does. (With
/// the session started again only when packets were past their time, the pictures had been
/// late for ten seconds, and the governor had taken them for a slow decoder and moved the
/// input to key frames.)
// TODO: tried with live HLS of two-second segments only. Low-Latency HLS runs about a second
// behind the live edge by design and takes its parts as they are made: whether its packets
// are ever taken with less than this in a healthy session has not been measured, and if they
// are, the session would start again in a loop. And the other direction is untested too: an
// origin that publishes faster than its time stamps run makes the held backlog grow until the
// position falls off the playlist, where the planner starts again at the live edge and this
// time line keeps its origin.
const STARVED: f64 = 0.3;

/// A session is not starved before it is this old: its lanes fill at their own pace at the
/// start, and a packet of a lane that came late is due with the first one.
const STARVED_AFTER: Duration = Duration::from_secs(10);

/// The time `secs` seconds from `now`, when that is within the horizon. A time in the past
/// is kept (so that packets already due leave in the order of their times), up to a
/// horizon back.
fn from_now(now: Instant, secs: f64) -> Due {
    let horizon = HORIZON.as_secs_f64();
    if secs.is_nan() || secs > horizon {
        return Due::Beyond(secs);
    }
    let t = if secs >= 0.0 {
        now.checked_add(Seconds::clamped(secs).to_duration())
    } else {
        let back = Seconds::clamped((-secs).min(horizon)).to_duration();
        Some(now.checked_sub(back).unwrap_or(now))
    };
    t.map_or(Due::Beyond(secs), Due::At)
}

/// Seconds from `a` to `b`, negative when `b` is earlier.
fn between(a: Instant, b: Instant) -> f64 {
    match b.checked_duration_since(a) {
        Some(d) => d.as_secs_f64(),
        None => -a.saturating_duration_since(b).as_secs_f64(),
    }
}

/// Media time to the clock, for a session that is not scheduled: the first packet is due
/// [`START`] after it arrives and every other packet as much later as its time is later.
#[derive(Debug, Default)]
pub(super) struct Timeline {
    /// When the first packet is due, and its media time in seconds.
    origin: Option<(Instant, f64)>,
}

impl Timeline {
    /// When the packet of media time `t` (seconds) is due. A time before the first
    /// packet's is due with it.
    pub(super) fn live(&mut self, now: Instant, t: f64) -> Due {
        if !t.is_finite() {
            return Due::Beyond(t);
        }
        let (first, t_0) = *self
            .origin
            .get_or_insert_with(|| (now.checked_add(START).unwrap_or(now), t));
        let ahead = between(now, first) + (t - t_0).max(0.0);
        // An origin that publishes slower than its time stamps run (its clock is slow, or it
        // stopped for a while) uses up what the session started behind the live edge by, and
        // from then on every segment comes after its time: two seconds of packets at once,
        // every two seconds, which no buffer downstream is made for. The session cannot get
        // its start back by waiting; a new one starts behind the live edge again.
        if ahead < STARVED && now.saturating_duration_since(first) > STARVED_AFTER {
            return Due::Starved(STARVED - ahead);
        }
        from_now(now, ahead)
    }

    /// When the packet of air time `air` (seconds since the Unix epoch) is due, the wall
    /// clock being `unix_now`.
    pub(super) fn scheduled(now: Instant, air: f64, unix_now: f64) -> Due {
        let ahead = air - unix_now;
        if ahead < -LATE {
            return Due::Late;
        }
        from_now(now, ahead)
    }
}

/// What the merger holds of each lane.
#[derive(Debug)]
pub(super) struct Held {
    lanes: Vec<HeldLane>,
}

#[derive(Debug, Clone, Copy, Default)]
struct HeldLane {
    weight: usize,
    /// When the packet last taken from the lane is due.
    last: Option<Instant>,
}

impl Held {
    /// Nothing held of `n` lanes.
    pub(super) fn new(n: usize) -> Self {
        Held {
            lanes: vec![HeldLane::default(); n],
        }
    }

    /// Whether the merger takes another packet from `lane` now.
    pub(super) fn takes(&self, lane: usize, now: Instant) -> bool {
        self.lanes.get(lane).is_some_and(|l| {
            l.weight < HELD_BUDGET
                && l.last
                    .is_none_or(|t| t.saturating_duration_since(now) <= WINDOW)
        })
    }

    /// A packet of `lane`, of `weight` and due at `due`, is now held.
    pub(super) fn add(&mut self, lane: usize, weight: usize, due: Instant) {
        if let Some(l) = self.lanes.get_mut(lane) {
            l.weight = l.weight.saturating_add(weight);
            l.last = Some(due);
        }
    }

    /// A held packet of `lane`, of `weight`, went out.
    pub(super) fn remove(&mut self, lane: usize, weight: usize) {
        if let Some(l) = self.lanes.get_mut(lane) {
            l.weight = l.weight.saturating_sub(weight);
        }
    }

    /// The weight held of all lanes.
    #[cfg(test)]
    pub(super) fn weight(&self) -> usize {
        self.lanes.iter().map(|l| l.weight).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(d: Due) -> Instant {
        match d {
            Due::At(t) => t,
            other => panic!("{other:?}"),
        }
    }

    /// The audit's packet: a `tfdt` of 0x7FFFFFFFFFFFFFFF after one of zero.
    /// `Instant + Duration::from_secs_f64(t - t_0)` panicked.
    #[test]
    fn extreme_times_are_beyond_the_horizon_not_a_panic() {
        let now = Instant::now();
        let mut tl = Timeline::default();
        assert_eq!(at(tl.live(now, 0.0)), now + START);
        let huge = i64::MAX as f64;
        for t in [
            huge,
            huge / 90_000.0,
            1e300,
            f64::MAX,
            f64::INFINITY,
            61.0,
            1e12,
        ] {
            assert!(matches!(tl.live(now, t), Due::Beyond(_)), "{t}");
        }
        assert!(matches!(tl.live(now, f64::NAN), Due::Beyond(_)));
        // from the other end of i64 to this one
        let mut tl = Timeline::default();
        let _ = tl.live(now, i64::MIN as f64);
        assert!(matches!(tl.live(now, huge), Due::Beyond(_)));
        // a time that is not a number of seconds is never the session's first
        for first in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut tl = Timeline::default();
            assert!(matches!(tl.live(now, first), Due::Beyond(_)), "{first}");
            assert_eq!(at(tl.live(now, 1.0)), now + START);
        }
        // times before the first are due with it, however far before
        let mut tl = Timeline::default();
        let _ = tl.live(now, 100.0);
        for t in [99.0, 0.0, -1e300, i64::MIN as f64] {
            assert_eq!(at(tl.live(now, t)), now + START, "{t}");
        }
    }

    #[test]
    fn packets_are_due_as_far_apart_as_their_times() {
        let now = Instant::now();
        let mut tl = Timeline::default();
        assert_eq!(at(tl.live(now, 1000.0)), now + START);
        assert_eq!(
            at(tl.live(now, 1002.5)),
            now + START + Duration::from_millis(2500)
        );
        // later by the clock, the same packet times are due at the same instants, also
        // when those are past
        let later = now + Duration::from_secs(10);
        assert_eq!(
            at(tl.live(later, 1002.5)),
            now + START + Duration::from_millis(2500)
        );
        let due = at(tl.live(later, 1030.0));
        assert!(
            due.duration_since(now + START + Duration::from_secs(30)) < Duration::from_micros(1)
        );
        // a packet taken half a second before its time is held; one taken 0.2 s before it
        // is an origin that has fallen behind (not at a session's start)
        let older = now + Duration::from_secs(12);
        assert!(matches!(tl.live(older, 1012.0), Due::At(_)));
        assert!(matches!(tl.live(older, 1011.7), Due::Starved(_)));
        assert!(matches!(
            tl.live(now + Duration::from_secs(5), 1000.0),
            Due::At(_)
        ));
        // 59 s ahead of the clock is held, 61 s is a jump
        assert!(matches!(tl.live(later, 1000.0 + 10.0 + 59.0), Due::At(_)));
        assert!(matches!(
            tl.live(later, 1000.0 + 10.0 + 61.0),
            Due::Beyond(_)
        ));
    }

    #[test]
    fn scheduled_packets_are_due_at_their_air_time() {
        let now = Instant::now();
        let unix = 1_795_834_800.0;
        assert_eq!(
            at(Timeline::scheduled(now, unix + 8.0, unix)),
            now + Duration::from_secs(8)
        );
        assert_eq!(
            at(Timeline::scheduled(now, unix - 0.25, unix)),
            now - Duration::from_millis(250),
            "just past"
        );
        assert_eq!(Timeline::scheduled(now, unix - 0.75, unix), Due::Late);
        assert_eq!(Timeline::scheduled(now, f64::NEG_INFINITY, unix), Due::Late);
        for air in [unix + 61.0, unix + 1e12, 1e300, f64::INFINITY, f64::NAN] {
            assert!(
                matches!(Timeline::scheduled(now, air, unix), Due::Beyond(_)),
                "{air}"
            );
        }
    }

    /// The merger stops taking from a lane whose last packet is due beyond the window, or
    /// whose held packets weigh the budget, and goes on taking from the others.
    #[test]
    fn a_lane_is_taken_from_within_the_window_and_the_budget() {
        let now = Instant::now();
        let mut h = Held::new(2);
        assert!(h.takes(0, now) && h.takes(1, now));
        assert!(!h.takes(2, now), "no such lane");
        h.add(0, 1000, now + Duration::from_secs(1));
        assert!(h.takes(0, now));
        h.add(0, 1000, now + Duration::from_secs(3));
        assert!(!h.takes(0, now), "the last one is due 3 s ahead");
        assert!(h.takes(1, now));
        assert!(
            h.takes(0, now + Duration::from_secs(1)),
            "2 s ahead by then"
        );
        assert!(h.takes(0, now + Duration::from_secs(100)), "long past");
        h.add(1, HELD_BUDGET - 1, now);
        assert!(h.takes(1, now));
        h.add(1, 1, now);
        assert!(!h.takes(1, now), "the budget");
        h.remove(1, 1);
        assert!(h.takes(1, now));
        h.remove(1, usize::MAX);
        assert_eq!(h.weight(), 2000);
    }
}
