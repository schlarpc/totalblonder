//! What the contracts written from the standards before the code was read
//! (`contracts/blind.rs`) found in the code. Each test states the standard's rule on the
//! mux's own output with the smallest input found. Each failed when it was written and was
//! `#[ignore]`d until the commit that fixed its finding (2026-12-02). A new finding is added
//! here the same way: failing, `#[ignore]`d with the clause it breaks. The ones still
//! ignored are open (`cargo test -p tb-mux --test blind_findings -- --ignored`).
#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

mod common;

use common::*;
use tb_mux::carousel::Carousel;
use tb_mux::*;
use tb_psip::build::{Table, TableKind, TableSet};
use tb_ts::section::{Kind, Long, Section, TableId};
use tb_ts::{Packet, Pid, STC_HZ, Stc};

fn pid_of(p: &Packet) -> u16 {
    u16::from_be_bytes([p.0[1], p.0[2]]) & 0x1FFF
}

/// A buffer of the T-STD in the standard's units, exact: `size` bytes, drained at `rate`
/// bit/s while it holds anything; a transport packet enters whole (188 bytes) at the start
/// of its slot (the convention of the code under test; over the slot would be kinder by a
/// few bytes at most).
struct Std {
    size: u128,
    rate: u128,
    level: u128, // bits × 27 000 000
    at: u64,
    worst: u128,
}

impl Std {
    fn new(size_bytes: u64, rate: u64) -> Self {
        Std {
            size: u128::from(size_bytes) * 8 * u128::from(STC_HZ),
            rate: u128::from(rate),
            level: 0,
            at: 0,
            worst: 0,
        }
    }
    fn packet(&mut self, now: u64) {
        self.level = self
            .level
            .saturating_sub(u128::from(now.saturating_sub(self.at)) * self.rate);
        self.at = now;
        self.level += 188 * 8 * u128::from(STC_HZ);
        self.worst = self.worst.max(self.level);
    }
    /// The most it held, bytes (rounded up).
    fn worst_bytes(&self) -> u64 {
        self.worst.div_ceil(8 * u128::from(STC_HZ)) as u64
    }
    fn size_bytes(&self) -> u64 {
        (self.size / (8 * u128::from(STC_HZ))) as u64
    }
}

/// The PMT of program 1 as `tables(1)` has it, with `body` bytes of descriptors more: two
/// transport packets, as a program with several audio tracks has (SPEC §6.5: "a PMT may take
/// two").
fn fat_pmt(set: &TableSet, body: usize) -> Table {
    let old = set
        .tables
        .iter()
        .find(|t| matches!(t.kind, TableKind::Pmt(_)))
        .unwrap();
    let section = Section::long(
        Kind::Psi,
        Long {
            table_id: TableId::PMT,
            extension: 1,
            version: old.version.next(),
            current: true,
            number: 0,
            last: 0,
        },
        &vec![0xAA; body],
    )
    .unwrap();
    assert_eq!(section.packets(), 2);
    Table {
        pid: old.pid,
        kind: old.kind,
        version: old.version.next(),
        sections: vec![section],
    }
}

/// H.222.0 §2.4.2.3: "Complete transport stream packets containing system information, for
/// the program selected for decoding, enter the system transport buffer, TBsys … whose PID
/// values are 0 … and all transport stream packets identified via the program association
/// table as having the program_map_PID value for the selected program"; "The transport
/// buffer size is fixed at 512 bytes"; §2.4.2.6: "TBn and TBsys shall not overflow".
///
/// One program. Its PMT is two packets and is switched to (`Carousel::switch`, what
/// `Mux::pmt_at` does at any change of a stream) in the slot a PAT went: PAT, PMT, PMT in
/// three slots are 564 bytes less 10 drained. The carousel admitted each against a transport
/// buffer of its own PID; it now holds the PMT's second packet until the program's TBsys has
/// room.
#[test]
fn tbsys_of_a_program_holds_the_pat_and_its_pmt() {
    let clock = SlotClock::new(TsRate::DEFAULT, Stc(0));
    let set = tables(1);
    let pmt = fat_pmt(&set, 200);
    let mut car = Carousel::new(Periods::default(), 1, None);
    car.set(&set, 0, |_| Some(0));
    let mut tbsys = Std::new(512, 1_000_000);
    let mut switched = false;
    for n in 0..30_000u64 {
        let now = clock.stc(n).0;
        let Some(p) = car.next_packet(now, None) else {
            continue;
        };
        let pid = pid_of(&p);
        if pid == 0 || pid == pmt.pid.get() {
            tbsys.packet(now);
        }
        if pid == 0 && !switched && n > 5_000 {
            switched = car.switch(&pmt, now);
        }
    }
    assert!(switched);
    assert!(
        tbsys.worst_bytes() <= tbsys.size_bytes(),
        "TBsys of program 1 held {} bytes of 512",
        tbsys.worst_bytes()
    );
}

/// A/65 §7.1 and SCTE 54 §7.8.1.2: each PSIP PID "shall adhere to an STD model with …
/// sb_leak_rate 625 (250,000 bps), sb_size 1024"; H.222.0 §2.6.30: "bytes of transport
/// stream packets of the associated program element(s) … are input to a buffer SBn … The
/// buffer SBn shall never overflow". The carousel counted 184 bytes a packet (until
/// 2026-12-02).
///
/// A guide alone on its PID (no PAT, PMT or base PID beside it, so the budget of all tables
/// leaves the PID more than 250 kbit/s).
#[test]
fn the_smoothing_buffer_of_a_psip_pid_takes_whole_packets() {
    let clock = SlotClock::new(TsRate::DEFAULT, Stc(0));
    let mut set = flood_tables(1);
    set.tables.retain(|t| matches!(t.kind, TableKind::Eit(0)));
    assert_eq!(set.tables.len(), 1);
    let pid = set.tables[0].pid.get();
    // (always due)
    let periods = Periods {
        eit0: MS,
        ..Periods::default()
    };
    let mut car = Carousel::new(periods, 1, None);
    car.set(&set, 0, |_| Some(0));
    let mut sb = Std::new(1024, 250_000);
    for n in 0..(5 * 25_798u64) {
        let now = clock.stc(n).0;
        if let Some(p) = car.next_packet(now, None) {
            assert_eq!(pid_of(&p), pid);
            sb.packet(now);
        }
    }
    assert!(
        sb.worst_bytes() <= sb.size_bytes(),
        "the smoothing buffer of PID {pid:#x} held {} bytes of 1024",
        sb.worst_bytes()
    );
}

/// The same with every table of a carrier (the flood of `flood_tables`): whether the budget
/// of all tables keeps a guide PID under its 250 kbit/s by itself.
#[test]
fn the_smoothing_buffers_of_a_whole_table_set() {
    let clock = SlotClock::new(TsRate::DEFAULT, Stc(0));
    let set = flood_tables(2);
    let mut car = Carousel::new(Periods::default(), 2, None);
    car.set(&set, 0, |n| Some(usize::from(n) - 1));
    let mut sb: std::collections::HashMap<u16, Std> = std::collections::HashMap::new();
    for n in 0..(20 * 25_798u64) {
        let now = clock.stc(n).0;
        if let Some(p) = car.next_packet(now, None) {
            let pid = pid_of(&p);
            if pid == 0x1FFB || (0x1D00..=0x1E80).contains(&pid) {
                sb.entry(pid)
                    .or_insert_with(|| Std::new(1024, 250_000))
                    .packet(now);
            }
        }
    }
    for (pid, b) in &sb {
        assert!(
            b.worst_bytes() <= 1024,
            "the smoothing buffer of PID {pid:#x} held {} bytes of 1024",
            b.worst_bytes()
        );
    }
}

/// H.264 Table A-1 has levels 6, 6.1 and 6.2 (level_idc 60, 61, 62; MaxBR 240 000, 480 000,
/// 800 000); `avc_level_limits` says "None for a level H.264 does not define" and had none of
/// the three (until 2026-12-02).
#[test]
fn h264_levels_6_have_limits() {
    assert_eq!(tb_mux::tstd::avc_level_limits(60), Some((240_000, 240_000)));
    assert_eq!(tb_mux::tstd::avc_level_limits(61), Some((480_000, 480_000)));
    assert_eq!(tb_mux::tstd::avc_level_limits(62), Some((800_000, 800_000)));
    assert!(VideoTstd::h264(100, 60, None).is_some());
}

fn one_program(rate: TsRate, pcr_interval: u64, rx_bps: u64, es_bps: u64) -> Mux {
    let mut m = Mux::new(MuxConfig {
        rate,
        stc0: Stc(1_000_000_000),
        programs: vec![ProgramConfig {
            key: ProgramKey(0),
            number: 1,
            video: VideoConfig {
                pid: Pid::new(0x31).unwrap(),
                rx_bps,
                rate_bps: ts_rate_for(es_bps, 30_000, 1001, 30),
                buffer_delay: D,
                es_priority_on_key: false,
                codec: tb_mux::VideoCodec::Mpeg2,
                mb: None,
            },
            audio: vec![],
            pcr_interval,
        }],
        periods: Periods::default(),
        stt: None,
        queue_limit: 64,
        token_depth: 2,
    })
    .expect("a PCR interval of 100 ms is accepted");
    m.set_tables(&tables(1));
    m
}

/// The gaps between the PCRs of PID 0x31 in the output, by their own values (27 MHz).
fn run_pcr(m: &mut Mux, es_bps: u64, seconds: u64) -> u64 {
    let mut enc = FakeVideo {
        t0: 1_000_000_000 + D + 10 * MS,
        coded: 0,
        es_bps,
    };
    let mut next = enc.next_au();
    let (mut last, mut worst) = (None::<u64>, 0u64);
    let slots = seconds * m.clock().rate().bps() / 1504;
    for _ in 0..slots {
        let now = m.clock().stc(m.slot()).0;
        while next.dts.0 <= now + D + 40 * MS {
            let _ = m.push_video(ProgramKey(0), next);
            next = enc.next_au();
        }
        let (n, p) = m.next_slot();
        // adaptation field with PCR_flag on the video PID
        if pid_of(&p) == 0x31 && p.0[3] & 0x20 != 0 && p.0[4] >= 7 && p.0[5] & 0x10 != 0 {
            let v = m.clock().pcr_stc(n).0;
            if let Some(l) = last {
                worst = worst.max(v - l);
            }
            last = Some(v);
        }
    }
    worst
}

/// H.222.0 §2.7.2: "the time interval between the bytes containing the last bit of
/// program_clock_reference_base fields in successive occurrences of the PCRs … shall be less
/// than or equal to 0.1 s". `Mux::new` accepts `pcr_interval` up to 100 ms, and the
/// configuration `tuning.output.pcr_interval_ms` up to 100 with `carrier_rate_bps` from
/// 1 Mbit/s. A PCR was due "one slot early" with 64 ticks allowed for the PCR's byte in its
/// packet; that byte is 80 bits in, more than 64 ticks below 33.75 Mbit/s, so at exactly
/// 100 ms and a slow carrier the PCR after a slot that was just not due was over 0.1 s
/// (2,700,432 ticks at 2 Mbit/s; at 38.8 Mbit/s 2,699,177 and at 26.97 Mbit/s 2,699,672 in
/// 30 s, within). Since 2026-12-02 it is due by the PCR's own time, early by what it may
/// wait for its slot.
#[test]
fn a_pcr_interval_of_100_ms_keeps_0_1_s() {
    let mut m = one_program(
        TsRate::new(2_000_000).unwrap(),
        100 * MS,
        18_000_000,
        1_000_000,
    );
    let worst = run_pcr(&mut m, 1_000_000, 30);
    assert!(worst > 0);
    assert!(
        worst <= STC_HZ / 10,
        "a PCR came {worst} ticks after the one before (0.1 s is 2,700,000)"
    );
}

/// The longest start-to-start gap of any PMT of `n` programs over ten seconds.
fn worst_pmt_gap(n: u16) -> u64 {
    let clock = SlotClock::new(TsRate::DEFAULT, Stc(0));
    let set = tables(n);
    let mut car = Carousel::new(Periods::default(), usize::from(n), None);
    car.set(&set, 0, |p| Some(usize::from(p) - 1));
    for s in 0..(10 * 25_798u64) {
        let _ = car.next_packet(clock.stc(s).0, None);
    }
    let pmt: Vec<u16> = set
        .tables
        .iter()
        .filter(|t| matches!(t.kind, TableKind::Pmt(_)))
        .map(|t| t.pid.get())
        .collect();
    car.stats()
        .iter()
        .filter(|s| pmt.contains(&s.pid.get()))
        .map(|s| s.max_gap)
        .max()
        .unwrap()
}

/// A/53-3 §5.4.1 and SCTE 54 §7.5: a PMT's next occurrence at most 400 ms after the last
/// byte of the one before, for any number of programs. The carousel's budget was a constant
/// (`TABLE_BUDGET_BPS`), a PMT is at least a packet per program per period, and nothing
/// refused a carrier whose base tables need more (until 2026-12-02: the budget follows
/// them).
#[test]
fn every_pmt_within_400_ms_with_many_programs() {
    // (with the fixed budget 37 programs kept it, 392 ms, and 38 did not, 414 ms)
    let worst = worst_pmt_gap(38);
    assert!(
        worst <= 400 * MS,
        "a PMT came {} ms after the one before",
        worst / MS
    );
}

/// The same for every base table and other numbers of programs: PAT 100 ms, PMT 400 ms
/// (A/53-3 §5.4.1, SCTE 54 §7.5), MGT 150 ms, CVCT 400 ms (A/65 Table 7.1), start to start
/// (which is no less than from the last byte of one to the next). The budget follows what
/// they need (`budget_for`): the plan's 300 kbit/s up to 18 programs here (164 kbit/s
/// needed), more from 30 (248 kbit/s needed, 334 with the quarter and the burst). And in
/// no second more than the budget.
///
/// What no budget mends is refused where a carrier is planned (`check_tables`, which the
/// configuration loader asks): with 64 programs the CVCT is long enough on the PSIP base
/// PID's smoothing buffer that the MGT behind it comes 174 ms after the one before.
#[test]
fn the_base_tables_keep_their_intervals_or_are_refused() {
    use tb_mux::carousel::{budget_for, check_tables};
    for n in [1u16, 6, 18, 30, 36, 40, 50, 64] {
        let clock = SlotClock::new(TsRate::DEFAULT, Stc(0));
        let set = tables(n);
        let mut car = Carousel::new(Periods::default(), usize::from(n), None);
        car.set(&set, 0, |p| Some(usize::from(p) - 1));
        let budget = car.budget_bps();
        assert_eq!(budget, budget_for(car.base_demand_bps()));
        assert_eq!(budget == TABLE_BUDGET_BPS, n <= 18, "{n}: {budget}");
        // (and never more than the budget in any one second)
        let mut sent: Vec<u64> = Vec::new();
        let mut most = 0;
        for s in 0..(10 * 25_798u64) {
            let now = clock.stc(s).0;
            if car.next_packet(now, None).is_some() {
                sent.push(now);
                let from = sent.partition_point(|&t| t + STC_HZ <= now);
                most = most.max(sent.len() - from);
            }
        }
        assert!(most as u64 * 1504 <= budget, "{n}: {most} packets in a second");
        let p = Periods::default();
        let mut slow = 0;
        for st in car.stats() {
            let limit = match st.period {
                x if x == p.pat => 100 * MS,
                x if x == p.pmt => 400 * MS,
                x if x == p.mgt => 150 * MS,
                x if x == p.cvct => 400 * MS,
                _ => continue,
            };
            if st.max_gap > limit {
                slow += 1;
                assert_eq!((n, st.period, st.pid.get()), (64, p.mgt, 0x1FFB));
            }
        }
        assert_eq!(slow, usize::from(n == 64));
        // the check a planner asks finds the same (with the STT, which the run above left out)
        let stt = SttConfig {
            leap: tb_psip::gps::LeapSeconds(18),
            dst: tb_psip::gps::DstRule::Us,
        };
        let c = check_tables(&set, p, Some(stt), TsRate::DEFAULT);
        assert!(c.budget_bps >= budget && c.budget_bps <= budget + 3_000);
        assert_eq!(
            c.slow.iter().map(|s| s.kind).collect::<Vec<_>>(),
            if n == 64 {
                vec![Some(TableKind::Mgt)]
            } else {
                vec![]
            },
            "{n}: {:?}",
            c.slow
        );
    }
}

/// No public function refuses a delivery rate of 0 after `Mux::new`
/// (`Mux::set_video_rate`). With the credit of an idle bucket an access unit of a packet or
/// two still starts, and its model time is `from + SlotClock::ticks_for(packets, 0)`, which
/// is `u64::MAX`: an overflow (a panic where overflow is checked).
#[test]
fn a_video_rate_of_zero_does_not_panic() {
    let mut m = mux(1, 4_000_000);
    m.set_video_rate(ProgramKey(0), 0);
    let t = m.clock().stc(m.slot()).0;
    m.push_video(
        ProgramKey(0),
        VideoAu {
            data: vec![0; 100],
            pts: Stc(t + D / 2),
            dts: Stc(t + D / 2),
            keyframe: true,
            reconfig: None,
            max_bps: None,
        },
    )
    .unwrap();
    for _ in 0..30_000 {
        m.next_slot();
    }
    // the same from a stream's own parameters, and from an access unit's planned rate
    let mut m = mux(1, 4_000_000);
    let t = m.clock().stc(m.slot()).0;
    for (j, rate) in [(0u64, Some(0)), (1, None), (2, Some(0))] {
        let mut r = VideoReconfig::new(
            &VideoTstd::mpeg2(Mpeg2Level::Main, 1_835_008, 4_000_000),
            0,
            D,
        );
        r.rate_bps = rate;
        r.rx_bps = 0;
        m.push_video(
            ProgramKey(0),
            VideoAu {
                data: vec![0; 5_000],
                pts: Stc(t + D / 2 + j * FRAME),
                dts: Stc(t + D / 2 + j * FRAME),
                keyframe: true,
                reconfig: Some(r),
                max_bps: Some(0),
            },
        )
        .unwrap();
    }
    for _ in 0..60_000 {
        m.next_slot();
    }
}

/// `Carousel::set` divides by each table's period to spread the tables over their first
/// period, and nothing refuses a period of 0 (`Periods` is a plain struct, `Mux::new` has no
/// error for it).
#[test]
fn a_table_period_of_zero_does_not_panic() {
    let periods = Periods {
        pat: 0,
        pmt: 0,
        mgt: 0,
        cvct: 0,
        stt: 0,
        eit0: 0,
        eit_near: 0,
        eit_far: 0,
        ett_near: 0,
        ett_far: 0,
        rrt: 0,
    };
    let clock = SlotClock::new(TsRate::DEFAULT, Stc(0));
    let mut car = Carousel::new(periods, 2, None);
    car.set(&flood_tables(2), 0, |n| Some(usize::from(n) - 1));
    car.restart(5);
    let mut sent = 0;
    for n in 0..30_000u64 {
        sent += u64::from(car.next_packet(clock.stc(n).0, None).is_some());
    }
    // (and still within the budget)
    assert!(sent > 0 && sent * 1504 <= 2 * car.budget_bps(), "{sent}");
}

/// One MPEG-2 program at Main level: 6 Mbit/s, vbv_buffer_size 112 (1,835,008 bits), so D is
/// 305.8 ms. Its first picture is `first` bytes and has `lead` ticks to its decoding time
/// when the mux starts; fourteen small pictures follow. Delivered at `rate`.
fn near_the_buffer(first: usize, lead: u64, rate: u64) -> Mux {
    let (vbv, es) = (112 * 16_384u64, 6_000_000u64);
    let d = vbv * STC_HZ / es;
    let tstd = VideoTstd::mpeg2(Mpeg2Level::Main, vbv, es);
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![ProgramConfig {
            key: ProgramKey(0),
            number: 1,
            video: VideoConfig::new(Pid::new(0x31).unwrap(), &tstd, rate, d),
            audio: vec![],
            pcr_interval: 30 * MS,
        }],
        periods: Periods::default(),
        stt: None,
        queue_limit: 64,
        token_depth: 2,
    })
    .unwrap();
    m.set_tables(&tables(1));
    let t0 = m.clock().stc(0).0 + lead;
    for j in 0..15u64 {
        let dts = Stc(t0 + j * FRAME);
        m.push_video(
            ProgramKey(0),
            VideoAu {
                data: vec![0x55; if j == 0 { first } else { 2_000 }],
                pts: dts,
                dts,
                keyframe: j == 0,
                reconfig: None,
                max_bps: None,
            },
        )
        .unwrap();
    }
    for _ in 0..(TsRate::DEFAULT.bps() / 1504) {
        m.next_slot();
    }
    m
}

/// H.222.0 §2.4.2.6: "EBn shall not underflow": every byte of an access unit is in EBn at
/// its decoding time. SPEC §6.6: "If an AU can no longer be delivered by its DTS, the mux
/// drops it and the pictures after it up to the next keyframe". The other direction is the
/// encoder's promise (SPEC §6.3): a picture that fits the buffer arrives when the mux
/// delivers it at the stream's rate from `DTS − D`, so the mux must not drop it (when it
/// leaves a packet's time for the PES after it to start by its DTS, SPEC §6.6).
///
/// A transport packet is 188 bytes of which 4 are its header (H.222.0 §2.4.3.2): it carries
/// 184 bytes of the PES packet, and 176 only when it has the adaptation field of a PCR (8
/// bytes, §2.4.3.4), which one packet in about a hundred has at this rate. The lateness test
/// counted 176 for every packet: 4.6 % more time than the picture needs.
///
/// A picture of 97 % of the buffer (222,494 bytes): 1,210 packets, 1,211 with the PCRs they
/// carry, take 294.6 ms of the 305.8 ms the picture has, and the mux's own model of the
/// encoder's channel (`video_model_late`) says so; the lateness test asked for 1,266
/// packets, more time than there is, and dropped the picture and the fourteen after it
/// (until 2026-12-02).
#[test]
fn a_picture_that_arrives_in_time_is_not_dropped() {
    let d = 112 * 16_384 * STC_HZ / 6_000_000;
    let first = 112 * 16_384 / 8 * 97 / 100;
    let rate = ts_rate_for(6_000_000, 30_000, 1001, 30);
    let m = near_the_buffer(first, d + 10 * MS, rate);
    // it arrives in time on the channel the encoder counts on, with the PCRs it can carry
    // (one each 30 ms less a slot, and one on its first packet), and the slot it ends in
    let pcrs = 2 + d / (29 * MS);
    let packets = (first as u64 + 19 + 8 * pcrs).div_ceil(184);
    // (and the first packet of the picture after it, with the 32 slots it may wait for one)
    let needs = SlotClock::ticks_for(packets + 1, rate) + 32 * m.clock().slot_ticks();
    assert!(needs < d, "{needs} of {d} ticks");
    let s = m.program_stats(ProgramKey(0)).unwrap();
    assert_eq!(s.video_model_late, 0);
    assert_eq!(
        (s.video_dropped, s.video_aus, s.video_sent_late),
        (0, 15, 0),
        "dropped as late: {:?}",
        s.last_late
    );
}

/// The other direction: a picture that cannot arrive even with every slot of the carrier is
/// dropped, with the pictures after it up to the next key frame, and none of it is sent. (The
/// carrier takes this picture's 1.83 Mbit in 49 ms; it has 40 ms. Its delivery rate would
/// do: only the slots are short.)
#[test]
fn a_picture_that_cannot_arrive_is_dropped() {
    let m = near_the_buffer(229_000, 40 * MS, 38_000_000);
    let s = m.program_stats(ProgramKey(0)).unwrap();
    assert_eq!((s.video_dropped, s.video_aus), (15, 0));
    assert_eq!((s.video_packets, s.video_sent_late), (0, 0));
}

/// The same at 8 Mbit/s with a stream that fills its transport buffer: MP@ML video (Rx 18
/// Mbit/s on a carrier of 8) cannot, so the stream here is one whose Rx is 2.4 Mbit/s (H.264
/// with an HRD of 2 Mbit/s) delivered at 2.3 Mbit/s in large pictures: its packets wait for
/// TBn, and a PCR that is due waits behind them (H.222.0 §2.4.2.3: an adaptation-only packet
/// enters TBn too). The PCR is due early by the time TBn takes to make room.
#[test]
fn a_pcr_behind_video_packets_in_tbn_keeps_0_1_s() {
    for (rate, rx, es) in [
        (8_000_000, 2_400_000, 2_200_000),
        (8_000_000, 18_000_000, 6_000_000),
        (1_000_000, 18_000_000, 500_000),
        (26_970_000, 96_000_000, 15_000_000),
        (38_800_000, 18_000_000, 12_000_000),
    ] {
        let mut m = one_program(TsRate::new(rate).unwrap(), 100 * MS, rx, es);
        let worst = run_pcr(&mut m, es, 20);
        assert!(worst > 0);
        assert!(
            worst <= STC_HZ / 10,
            "{rate} bit/s, Rx {rx}: a PCR came {worst} ticks after the one before"
        );
        let s = m.program_stats(ProgramKey(0)).unwrap();
        assert_eq!(s.max_pcr_gap, Some(worst));
    }
}

/// An interval the carrier cannot keep is refused: at 1 Mbit/s a slot is 1.5 ms, and a PCR
/// may wait two of them and the transport buffer.
#[test]
fn a_pcr_interval_the_carrier_cannot_keep_is_refused() {
    let rate = TsRate::new(1_000_000).unwrap();
    let least = min_pcr_interval(rate, 1, 18_000_000);
    assert!(least > 6 * MS && least < 7 * MS, "{least}");
    let cfg = |pcr_interval| MuxConfig {
        rate,
        stc0: Stc(0),
        programs: vec![ProgramConfig {
            key: ProgramKey(0),
            number: 1,
            video: VideoConfig {
                pid: Pid::new(0x31).unwrap(),
                rx_bps: 18_000_000,
                rate_bps: 500_000,
                buffer_delay: D,
                es_priority_on_key: false,
                codec: tb_mux::VideoCodec::Mpeg2,
                mb: None,
            },
            audio: vec![],
            pcr_interval,
        }],
        periods: Periods::default(),
        stt: None,
        queue_limit: 64,
        token_depth: 2,
    };
    assert_eq!(
        Mux::new(cfg(least - 1)).err(),
        Some(ConfigError::PcrIntervalShort(least - 1, least))
    );
    assert!(Mux::new(cfg(least)).is_ok());
}

// ------------------------------------------------------------------------------------------
// Read in the first pass and not confirmed then; checked against the standards 2026-12-02.

/// SPEC §6.6: "A refused push (queue full, order) or an access unit lost on the way to the
/// carrier … makes the next one wait for a key frame": the picture after a lost one may
/// refer to it. `push_video` refuses an empty access unit (`PushError::Pes`) like the others,
/// and did not mark the stream.
#[test]
#[ignore = "a refused empty access unit does not make the next one wait for a key frame"]
fn a_refused_empty_access_unit_makes_the_next_wait_for_a_key_frame() {
    let mut m = mux(1, 4_000_000);
    let t0 = m.clock().stc(m.slot()).0 + D + 10 * MS;
    let au = |j: u64, len: usize, keyframe: bool| VideoAu {
        data: vec![j as u8; len],
        pts: Stc(t0 + j * FRAME),
        dts: Stc(t0 + j * FRAME),
        keyframe,
        reconfig: None,
        max_bps: None,
    };
    m.push_video(ProgramKey(0), au(0, 4_000, true)).unwrap();
    m.push_video(ProgramKey(0), au(1, 2_000, false)).unwrap();
    assert!(matches!(
        m.push_video(ProgramKey(0), au(2, 0, false)),
        Err(PushError::Pes(_))
    ));
    // (this one may refer to the one refused)
    m.push_video(ProgramKey(0), au(3, 2_000, false)).unwrap();
    m.push_video(ProgramKey(0), au(4, 4_000, true)).unwrap();
    m.set_dry_guard(ProgramKey(0), false);
    for _ in 0..(25_798 * 3 / 2) {
        m.next_slot();
    }
    let s = m.program_stats(ProgramKey(0)).unwrap();
    assert_eq!((s.video_aus, s.video_dropped), (3, 1), "{s:?}");
}

/// H.222.0 §2.4.2.3: "Bytes which are part of the PES packet header or its contents are
/// delivered to the main buffer Bn for audio elementary streams"; "In the case of audio, all
/// PES packet headers that are stored immediately before the access unit … are removed
/// simultaneously with the removal of the access unit"; §2.4.2.6: "Bn shall not overflow".
/// So a frame takes its 14-byte PES header of Bn too, until its PTS. The mux counted the
/// frames alone.
///
/// AC-3 at 128 kbit/s (512-byte frames) with a lead of 250 ms: five frames are 2,560 bytes
/// of the 2,592, and with their headers 2,630. (With the 40 ms lead of the server no more
/// than three frames are in the buffer, and it cannot happen.)
#[test]
#[ignore = "the audio main buffer Bn holds PES headers too (H.222.0 §2.4.2.3), the mux counts frames alone"]
fn the_audio_main_buffer_holds_the_pes_headers() {
    let apid = Pid::new(0x34).unwrap();
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs: vec![ProgramConfig {
            key: ProgramKey(0),
            number: 1,
            video: VideoConfig {
                pid: Pid::new(0x31).unwrap(),
                rx_bps: 18_000_000,
                rate_bps: 4_000_000,
                buffer_delay: D,
                es_priority_on_key: false,
                codec: tb_mux::VideoCodec::Mpeg2,
                mb: None,
            },
            audio: vec![AudioConfig {
                pid: apid,
                lead: 250 * MS,
                buffer_bytes: tb_mux::tstd::AC3_BUFFER_BYTES,
            }],
            pcr_interval: 30 * MS,
        }],
        periods: Periods::default(),
        stt: None,
        queue_limit: 64,
        token_depth: 2,
    })
    .unwrap();
    m.set_tables(&tables(1));
    let t0 = m.clock().stc(0).0 + 300 * MS;
    let mut pushed = 0u64;
    // (when each PES leaves Bn, and its bytes so far) and the most Bn held
    let mut held: std::collections::VecDeque<(u64, u64)> = std::collections::VecDeque::new();
    let mut most = 0;
    for _ in 0..(3 * 25_798u64) {
        let now = m.clock().stc(m.slot()).0;
        while t0 + pushed * AC3 < now + 400 * MS {
            let au = AudioAu {
                data: vec![0x0B; 512],
                pts: Stc(t0 + pushed * AC3),
                reconfig: None,
            };
            m.push_audio(ProgramKey(0), apid, au).unwrap();
            pushed += 1;
        }
        let (_, p) = m.next_slot();
        while held.front().is_some_and(|&(pts, _)| pts <= now) {
            held.pop_front();
        }
        let v = p.view().unwrap();
        if v.pid() != apid {
            continue;
        }
        if v.pusi() {
            let h = tb_ts::pes::parse(v.payload()).unwrap();
            held.push_back((h.pts.unwrap().get() * 300, 0));
        }
        held.back_mut().unwrap().1 += v.payload().len() as u64;
        most = most.max(held.iter().map(|&(_, b)| b).sum::<u64>());
    }
    assert!(most > 2_000, "{most}");
    assert!(most <= 2_592, "Bn held {most} bytes of 2,592");
}

/// `ts_rate_for`: "A conservative bound, not an estimate". What a stream needs at most:
/// its bytes, per access unit a PES header (19 bytes) and the stuffing of its last packet
/// (up to 183), and 8 bytes of adaptation field per PCR, all at 188/184: every byte of an
/// adaptation field takes the place of a byte of payload in a packet of 184. The PCR term
/// is not scaled, and one byte of stuffing too many per access unit makes up for it only
/// while the PCRs are few: at 30 pictures a second, from an interval of 6 ms up (the
/// plant's is 30 ms). Below, the bound is short: by 1.1 kbit/s at 1 ms.
#[test]
#[ignore = "open: ts_rate_for is not a bound for PCR intervals under 6 ms (its PCR term is not at 188/184)"]
fn ts_rate_for_is_a_bound_at_every_pcr_interval() {
    for pcr_ms in [1u64, 2, 5, 6, 30, 100] {
        for es in [500_000u64, 6_000_000, 19_000_000] {
            let r = ts_rate_for(es, 30_000, 1001, pcr_ms);
            // × 184 × 1001 × pcr_ms
            let need = 188
                * (u128::from(es) * 1001 * u128::from(pcr_ms)
                    + 8 * (19 + 183) * 30_000 * u128::from(pcr_ms)
                    + 8 * 8 * 1000 * 1001);
            assert!(
                u128::from(r) * 184 * 1001 * u128::from(pcr_ms) >= need,
                "{es} bit/s, a PCR every {pcr_ms} ms: {r}"
            );
        }
    }
}
