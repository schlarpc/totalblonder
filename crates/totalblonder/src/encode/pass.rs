//! Passthrough as a source of coded pictures beside the encoders: the access units the
//! program's video gate released (`crate::pass`), handed to the mux in decoding order when
//! their time has come and the statmux has granted what they need.
//!
//! It takes the place of the program's encoder while the input passes, so the hub's machinery
//! for a stream change (SPEC §12.1) carries both switches: the encoder before it is closed and
//! drained first (its last access unit ends its sequence), this stream's first access unit
//! carries the mux's parameters of the passed stream, and at the end its last access unit
//! carries the end of sequence the gate appended, before the next encoder's first. It codes
//! nothing: the pictures the hub gives it are dropped.
//!
//! **Pacing.** An access unit is handed to the carrier's queue no earlier than
//! [`LEAD`] before it may enter the decoder's buffer (`DTS − D`), so the queue holds a
//! bounded time of it (the mux starts it at `DTS − D` whatever the queue holds), and only
//! once the statmux has granted the rate the gate claimed for it ([`Passthrough::set_grant`]).
//! The claim rises well before that (the hub claims a group's rate as soon as the group is
//! released), so the wait should never happen; an access unit that does wait is counted
//! (`passthrough_grant_waits_total`), and one still waiting when its delivery should begin is
//! handed anyway and counted again (`passthrough_grant_late_total`), with a warning: holding
//! it longer would only make it later.

use std::collections::VecDeque;

use tb_m2v_encoder::Shown;
use tb_passthrough::{ClaimInterval, MuxParams, ReleasedAu};

use crate::devconv::Part;
use crate::encode::{Codec, Coded, Counters, Cx, Frame, ProgramEncoder};
use crate::pass::PassStats;
use crate::surface::SurfaceDevice;
use crate::time::HZ;
use crate::video::FrameProvider;

/// How long before `DTS − D` an access unit is handed to the carrier's queue: 0.3 s.
pub const LEAD: u64 = HZ * 3 / 10;

/// MPEG-2's sequence_end_code (H.262 §6.2.2) and H.264's end of sequence NAL unit
/// (H.264 §7.3.2.5), as the gate appends them.
const M2V_END: [u8; 4] = [0, 0, 1, 0xB7];
const H264_END: [u8; 4] = [0, 0, 1, 0x0A];

/// The passed stream of one program, as a [`ProgramEncoder`] (module documentation).
pub struct Passthrough {
    codec: Codec,
    queue: VecDeque<ReleasedAu>,
    claims: Vec<ClaimInterval>,
    /// The mux parameters of the stream (from its first access unit).
    params: Option<MuxParams>,
    /// The buffer delay of the stream (from its first access unit's parameters), ticks.
    d: u64,
    /// Process time now (the hub's wake time), and the grant (`None`: no statmux).
    now: u64,
    granted: Option<u64>,
    /// No more access units come: the queue is the rest of the stream.
    closing: bool,
    /// The access unit that ends the stream has been handed.
    ended: bool,
    /// The access unit at the head waited for the grant (counted once).
    waited: bool,
    stats: PassStats,
    ctx: tracing::Span,
    /// Access units handed.
    handed: u64,
    /// MPEG-2: what the stream's headers said, for repeats of its last picture
    /// ([`Passthrough::fill`]).
    tail: tb_m2v_syntax::tail::Tail,
}

impl Passthrough {
    /// A passed stream of `codec`, whose first access unit says its parameters.
    pub fn new(codec: Codec, stats: PassStats, ctx: tracing::Span) -> Passthrough {
        Passthrough {
            codec,
            queue: VecDeque::new(),
            claims: Vec::new(),
            params: None,
            d: 0,
            now: 0,
            granted: None,
            closing: false,
            ended: false,
            waited: false,
            stats,
            ctx,
            handed: 0,
            tail: tb_m2v_syntax::tail::Tail::new(),
        }
    }

    /// MPEG-2: what the stream's headers said so far.
    pub fn tail(&self) -> &tb_m2v_syntax::tail::Tail {
        &self.tail
    }

    /// MPEG-2 (the switch fill, SPEC §12.1): the stream goes on after its last access unit with
    /// `aus` (bytes, PTS, DTS on the program's timeline, 27 MHz), the repeats of its last
    /// picture ([`tb_m2v_syntax::tail::Tail::repeats`]); the end of sequence moves to the last
    /// of them. False, and nothing changes, when the last access unit was already handed.
    pub fn fill(&mut self, aus: Vec<(Vec<u8>, u64, u64)>) -> bool {
        let Some(last) = self.queue.back_mut() else {
            return false;
        };
        if last.data.ends_with(&M2V_END) {
            last.data.truncate(last.data.len() - M2V_END.len());
        }
        last.ends_stream = false;
        let n = aus.len();
        for (k, (data, pts, dts)) in aus.into_iter().enumerate() {
            let mut data = data;
            if k + 1 == n {
                data.extend_from_slice(&M2V_END);
            }
            self.queue.push_back(ReleasedAu {
                data,
                pts: tb_timeline::Ticks27(pts as i64),
                dts: tb_timeline::Ticks27(dts as i64),
                keyframe: false,
                reconfig: None,
                max_bps: None,
                ends_stream: k + 1 == n,
            });
        }
        true
    }

    /// Access units the gate released, in decoding order.
    pub fn push(&mut self, aus: Vec<ReleasedAu>) {
        for au in aus {
            if let Some(p) = au.reconfig {
                self.d = p.buffer_delay.0.max(0) as u64;
                self.params = Some(p);
            }
            if self.codec == Codec::Mpeg2 {
                self.tail.push(&au.data, au.pts.0);
            }
            self.queue.push_back(au);
        }
    }

    /// The mux parameters of the stream, once its first access unit has come.
    pub fn params(&self) -> Option<MuxParams> {
        self.params
    }

    /// The claims of the released groups not yet over.
    pub fn set_claims(&mut self, claims: Vec<ClaimInterval>) {
        self.claims = claims;
    }

    /// The highest rate a claim not yet over asks for, elementary bit/s.
    pub fn need(&self, now: u64) -> Option<u64> {
        self.claims
            .iter()
            .filter(|c| c.until.0 > now as i64)
            .map(|c| c.rate.es_bps)
            .max()
    }

    /// Process time now and what the statmux has granted the program (`None`: no statmux; the
    /// program's static rate covers every claim, which is at most its ceiling).
    pub fn set_grant(&mut self, now: u64, granted: Option<u64>) {
        self.now = now;
        self.granted = granted;
        self.claims.retain(|c| c.until.0 > now as i64);
    }

    /// Whether it holds no access unit.
    pub fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    /// The rate access unit `au` needs: the largest claim in force when its delivery may
    /// begin (`DTS − D`).
    fn needs(&self, au: &ReleasedAu) -> Option<u64> {
        let t = au.dts.0 - self.d as i64;
        self.claims
            .iter()
            .filter(|c| c.from.0 <= t && t < c.until.0)
            .map(|c| c.rate.es_bps)
            .max()
    }

    /// The next access unit due (module documentation: the pacing and the grant).
    fn next_au(&mut self) -> Option<Coded> {
        let head = self.queue.front()?;
        if self.closing && self.now == u64::MAX {
            // the end of the run: everything, now
            let au = self.queue.pop_front()?;
            return Some(self.coded(au));
        }
        let start = (head.dts.0.max(0) as u64).saturating_sub(self.d);
        if self.now + LEAD < start {
            return None;
        }
        if let (Some(g), Some(n)) = (self.granted, self.needs(head))
            && g < n
        {
            if !self.waited {
                self.waited = true;
                self.stats.grant_waits.inc();
            }
            if self.now < start {
                return None;
            }
            self.stats.grant_late.inc();
            tracing::warn!(
                parent: &self.ctx,
                granted_bps = g,
                needs_bps = n,
                late_ms = (self.now - start) / 27_000,
                "passthrough: an access unit's delivery began before the statmux granted its rate"
            );
        }
        self.waited = false;
        let au = self.queue.pop_front()?;
        Some(self.coded(au))
    }

    /// No more access units come: the last one queued ends the stream.
    fn end_stream(&mut self) {
        self.closing = true;
        // A stream that ends here without its end (the end of a run, or a switch the hub
        // carries out on its own) ends cleanly all the same.
        if !self.ended
            && let Some(last) = self.queue.back_mut()
            && !last.ends_stream
        {
            let end: &[u8] = match self.codec {
                Codec::Mpeg2 => &M2V_END,
                Codec::H264 => &H264_END,
            };
            if !last.data.ends_with(end) {
                last.data.extend_from_slice(end);
            }
            last.ends_stream = true;
        }
    }

    fn coded(&mut self, au: ReleasedAu) -> Coded {
        if au.ends_stream {
            self.ended = true;
        }
        self.handed += 1;
        self.stats.aus.inc();
        Coded {
            bits: au.data.len() as u64 * 8,
            data: au.data,
            pts: au.pts.0.max(0) / 300,
            dts: au.dts.0.max(0) / 300,
            keyframe: au.keyframe,
            q: 1.0,
            units: 1,
            ticket: 0,
            max_bps: au.max_bps,
        }
    }
}

impl<D: SurfaceDevice> ProgramEncoder<D> for Passthrough {
    fn codec(&self) -> Codec {
        self.codec
    }

    fn shown(&self, _cx: &Cx<'_, D>) -> Option<Shown> {
        None
    }

    fn slate(
        &mut self,
        _cx: &mut Cx<'_, D>,
        _provider: &mut dyn FrameProvider,
        _t: u64,
        _whole: bool,
    ) -> Result<bool, String> {
        Ok(false)
    }

    fn black(&mut self, _cx: &mut Cx<'_, D>) -> Result<(), String> {
        Ok(())
    }

    fn convert(&mut self, _cx: &mut Cx<'_, D>, _parts: &[Part]) -> bool {
        false
    }

    fn submit(
        &mut self,
        _cx: &mut Cx<'_, D>,
        _frame: Frame,
        _pts: i64,
        _cc: &[u8],
        _shown: Option<Shown>,
    ) -> Result<(), String> {
        Ok(())
    }

    fn take(&mut self, _cx: &mut Cx<'_, D>) -> Option<Coded> {
        self.next_au()
    }

    fn set_rate(&mut self, _cx: &mut Cx<'_, D>, _bps: u64) -> Result<u32, String> {
        // an inelastic program gets no encoder commands; nothing to do if one came
        Ok(0)
    }

    fn close(&mut self, _cx: &mut Cx<'_, D>) -> Result<(), String> {
        self.end_stream();
        Ok(())
    }

    fn closed(&self, _cx: &Cx<'_, D>) -> bool {
        self.closing && self.queue.is_empty()
    }

    fn release(self: Box<Self>, _cx: &mut Cx<'_, D>) {}

    fn counters(&self, _cx: &Cx<'_, D>) -> Option<Counters> {
        // not an encoder: its pictures are not the encoder's (nor the overload governor's)
        None
    }

    fn as_pass(&mut self) -> Option<&mut Passthrough> {
        Some(self)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;
    use tb_passthrough::RateClaim;
    use tb_timeline::Ticks27;

    fn au(dts: i64, reconfig: bool) -> ReleasedAu {
        ReleasedAu {
            data: vec![0, 0, 1, 0, 1, 2, 3],
            pts: Ticks27(dts + 900_900),
            dts: Ticks27(dts),
            keyframe: reconfig,
            max_bps: None,
            reconfig: reconfig.then_some(MuxParams {
                buffer_delay: Ticks27(HZ as i64 / 2),
                rx_bps: 1,
                ts_bps: 1,
                es_bps: 1,
                not_before: Ticks27(dts - HZ as i64 / 2),
                mpeg2: None,
            }),
            ends_stream: false,
        }
    }

    #[test]
    fn paced_by_dts_less_d_and_held_for_the_grant() {
        let stats = PassStats::default();
        let mut p = Passthrough::new(Codec::Mpeg2, stats.clone(), tracing::Span::none());
        let t0 = 10 * HZ as i64;
        p.push(vec![au(t0, true), au(t0 + 900_900, false)]);
        p.set_claims(vec![ClaimInterval {
            from: Ticks27(t0 - HZ as i64),
            until: Ticks27(t0 + HZ as i64),
            rate: RateClaim {
                es_bps: 5_000_000,
                ts_bps: 5_200_000,
            },
        }]);
        // too early: more than LEAD before DTS − D
        p.set_grant(t0 as u64 - HZ / 2 - LEAD - 1, None);
        assert!(p.next_au().is_none());
        // in time, no statmux: handed
        p.set_grant(t0 as u64 - HZ / 2 - LEAD, None);
        let c = p.next_au().unwrap();
        assert_eq!(c.dts, t0 / 300);
        // with the statmux and too little granted: it waits, counted once
        p.set_grant(t0 as u64 + 900_900 - HZ / 2 - LEAD, Some(4_000_000));
        assert!(p.next_au().is_none());
        assert!(p.next_au().is_none());
        assert_eq!(stats.grant_waits.get(), 1);
        // granted: it goes
        p.set_grant(t0 as u64 + 900_900 - HZ / 2 - LEAD, Some(5_000_000));
        assert!(p.next_au().is_some());
        assert_eq!(stats.grant_late.get(), 0);
        assert_eq!(stats.aus.get(), 2);
    }

    /// Each access unit goes to the mux with the rate its group was planned at, and the gate
    /// plans with the mux's margin.
    #[test]
    fn planned_rates_and_the_margin_reach_the_mux() {
        let mut p = Passthrough::new(Codec::Mpeg2, PassStats::default(), tracing::Span::none());
        let mut a = au(0, true);
        a.max_bps = Some(6_182_299);
        p.push(vec![a, au(900_900, false)]);
        p.now = u64::MAX;
        p.closing = true;
        assert_eq!(p.next_au().unwrap().max_bps, Some(6_182_299));
        assert_eq!(p.next_au().unwrap().max_bps, None);
        assert_eq!(
            tb_passthrough::delivery::DRY_MARGIN,
            tb_mux::VIDEO_DRY_MARGIN as i64
        );
    }

    #[test]
    fn a_stream_closed_without_its_end_gets_one() {
        let mut p = Passthrough::new(Codec::H264, PassStats::default(), tracing::Span::none());
        p.push(vec![au(0, true), au(900_900, false)]);
        p.end_stream();
        assert!(p.queue.back().unwrap().data.ends_with(&H264_END));
        assert!(p.queue.back().unwrap().ends_stream);
        // the end of the run: everything at once
        p.now = u64::MAX;
        assert!(p.next_au().is_some() && p.next_au().is_some());
        assert!(p.ended && p.queue.is_empty());
    }
}
