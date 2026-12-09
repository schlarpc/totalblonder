//! The mux fed by synthetic encoders for tens of seconds of stream time, its output re-parsed.
#![allow(clippy::unwrap_used, clippy::expect_used, missing_docs)]

mod common;
use common::*;

use std::io::Write;
use tb_mux::{AudioAu, PushError};
use tb_ts::Stc;

fn run(programs: u16, es_bps: u64, seconds: u64, dump: Option<&str>) -> (tb_mux::Mux, Report) {
    let (m, r, _) = run_mux(mux(programs, es_bps), programs, es_bps, seconds, dump);
    (m, r)
}

/// Feeds `m` synthetic encoders for `seconds` and checks its output, which is returned too.
fn run_mux(
    m: tb_mux::Mux,
    programs: u16,
    es_bps: u64,
    seconds: u64,
    dump: Option<&str>,
) -> (tb_mux::Mux, Report, Vec<(u64, tb_ts::Packet)>) {
    run_mux_with(m, programs, es_bps, seconds, dump, |_, _| {})
}

/// [`run_mux`], with `each` called before every slot with the mux and the slot's STC.
fn run_mux_with(
    mut m: tb_mux::Mux,
    programs: u16,
    es_bps: u64,
    seconds: u64,
    dump: Option<&str>,
    mut each: impl FnMut(&mut tb_mux::Mux, u64),
) -> (tb_mux::Mux, Report, Vec<(u64, tb_ts::Packet)>) {
    let t0 = m.clock().stc(0).0 + 600 * MS;
    let mut vids: Vec<FakeVideo> = (0..programs)
        .map(|_| FakeVideo {
            t0,
            coded: 0,
            es_bps,
        })
        .collect();
    let mut pending: Vec<Option<tb_mux::VideoAu>> = vec![None; programs as usize];
    let mut audio_next: Vec<u64> = vec![t0; programs as usize];
    let slots = seconds * 38_800_000 / 1504;
    let mut out = Vec::with_capacity(slots as usize);
    let mut file = dump.map(|p| std::fs::File::create(p).unwrap());
    for _ in 0..slots {
        let now = m.clock().stc(m.slot()).0;
        each(&mut m, now);
        // Encoders deliver about one frame period ahead of D (their output is "on time").
        for (i, v) in vids.iter_mut().enumerate() {
            loop {
                let au = pending[i].take().unwrap_or_else(|| v.next_au());
                if au.dts.0 > now + D + 2 * FRAME {
                    pending[i] = Some(au);
                    break;
                }
                match m.push_video(tb_mux::ProgramKey(i as u32), au) {
                    Ok(()) => {}
                    Err(PushError::Full) => panic!("queue full"),
                    Err(e) => panic!("{e}"),
                }
            }
            while audio_next[i] < now + 100 * MS {
                m.push_audio(
                    tb_mux::ProgramKey(i as u32),
                    tb_ts::Pid::new(0x34 + 0x10 * i as u16).unwrap(),
                    AudioAu {
                        data: vec![0x0B; 768],
                        pts: Stc(audio_next[i]),
                        reconfig: None,
                    },
                )
                .unwrap();
                audio_next[i] += AC3;
            }
        }
        let (n, p) = m.next_slot();
        if let Some(f) = &mut file {
            f.write_all(&p.0).unwrap();
        }
        out.push((n, p));
    }
    let video: Vec<u16> = (1..=programs).map(|i| 0x30 + 0x10 * (i - 1) + 1).collect();
    let audio: Vec<u16> = (1..=programs).map(|i| 0x30 + 0x10 * (i - 1) + 4).collect();
    let r = check(m.clock(), &out, &video, &audio);
    (m, r, out)
}

/// The guide flood of the security audit on a carrier near capacity. The tables want about
/// twice their share of the carrier; the carousel gives them the share and no more in any
/// second, the base tables keep their periods (SPEC §7.2: PAT 100 ms, PMT 400 ms, MGT 150 ms,
/// CVCT 400 ms; STT 1 s), audio and video lose nothing, and the guide is still sent, more
/// slowly, with the lost repetitions counted.
#[test]
fn a_guide_flood_stays_inside_the_table_budget() {
    use tb_psip::build::TableKind;
    let programs = 6;
    let flood = flood_tables(programs);
    let (calm_bytes, flood_bytes) = (table_bytes(&tables(programs)), table_bytes(&flood));
    assert!(flood_bytes > 20 * calm_bytes, "{calm_bytes} {flood_bytes}");
    // What the flood asks for at the carousel's periods, bit/s of packets.
    let periods = tb_mux::Periods::default();
    let wanted: u64 = flood
        .tables
        .iter()
        .map(|t| {
            let packets: u64 = t.sections.iter().map(|s| s.packets() as u64).sum();
            let period = match t.kind {
                TableKind::Pat => periods.pat,
                TableKind::Pmt(_) => periods.pmt,
                TableKind::Mgt => periods.mgt,
                TableKind::Cvct => periods.cvct,
                TableKind::Eit(0) => periods.eit0,
                TableKind::Eit(k) if k < 4 => periods.eit_near,
                TableKind::Eit(_) => periods.eit_far,
                TableKind::EventEtt(k) if k < 4 => periods.ett_near,
                TableKind::EventEtt(_) => periods.ett_far,
                TableKind::Rrt(_) => periods.rrt,
            };
            packets * 1504 * 27_000_000 / period
        })
        .sum();
    assert!(wanted > 2 * tb_mux::TABLE_BUDGET_BPS, "{wanted}");

    let mut m = mux(programs, 5_400_000);
    m.set_tables(&flood);
    let (m, r, out) = run_mux(m, programs, 5_400_000, 12, None);
    assert_eq!(
        (
            r.cc_errors,
            r.crc_errors,
            r.pcr_wrong,
            r.pes_late,
            r.pes_early
        ),
        (0, 0, 0, 0, 0),
        "{r:?}"
    );
    for i in 0..usize::from(programs) {
        let s = m.program_stats(tb_mux::ProgramKey(i as u32)).unwrap();
        assert_eq!((s.video_dropped, s.audio_dropped), (0, 0), "{s:?}");
    }
    for (pid, g) in &r.pcr_max_gap {
        assert!(*g <= 31 * MS, "PCR gap {} ms on {pid:#x}", g / MS);
    }

    // No second of the output, wherever it starts, has more table packets than the budget.
    let table = |pid: u16| {
        pid == 0 || pid == 0x1FFB || (0x1D00..=0x1E80).contains(&pid) || (pid & 0xF == 0)
    };
    let times: Vec<u64> = out
        .iter()
        .filter(|(_, p)| table(p.view().unwrap().pid().get()))
        .map(|(n, _)| m.clock().stc(*n).0)
        .collect();
    assert_eq!(times.len() as u64, m.stats().table_packets);
    let mut most = 0;
    let mut end = 0;
    for (i, t) in times.iter().enumerate() {
        while end < times.len() && times[end] - t < tb_ts::STC_HZ {
            end += 1;
        }
        most = most.max(end - i);
    }
    assert!(
        most as u64 * 1504 <= tb_mux::TABLE_BUDGET_BPS,
        "{most} table packets in one second"
    );
    // The budget was what held the tables: they used nearly all of it, and repetitions of the
    // guide were lost to it.
    assert!(times.len() as u64 * 1504 > 12 * tb_mux::TABLE_BUDGET_BPS * 85 / 100);
    assert!(m.table_deferrals() > 0);

    // The base tables kept their periods.
    let mut base = 0;
    for ((tid, pid), g) in &r.table_max_gap {
        let max = match tid {
            0x00 => 100,
            0x02 => 400,
            0xC7 => 150,
            0xC9 => 400,
            0xCD => 1000,
            _ => continue,
        };
        base += 1;
        assert!(*g <= max * MS, "table {tid:#x} on {pid:#x}: {} ms", g / MS);
    }
    assert_eq!(base, 1 + usize::from(programs) + 3);
    // The guide is sent all the same: every instance of EIT-0 came round more than once, and
    // an event description arrived.
    let eit0 = flood.tables.iter().find(|t| t.kind == TableKind::Eit(0));
    let eit0_pid = eit0.unwrap().pid.get();
    assert!(r.table_max_gap.contains_key(&(0xCB, eit0_pid)), "{r:?}");
    assert!(r.table_max_gap.keys().any(|(tid, _)| *tid == 0xCC));
}

fn table_bytes(set: &tb_psip::build::TableSet) -> u32 {
    set.tables.iter().map(tb_psip::build::Table::bytes).sum()
}

/// With an ordinary guide the budget holds nothing back.
#[test]
fn an_ordinary_guide_is_not_deferred() {
    let (m, _) = run(6, 5_400_000, 6, None);
    assert_eq!((m.table_overruns(), m.table_deferrals()), (0, 0));
}

/// Each section of EIT-0 comes round within 500 ms (A/65 §7.1, recommended; SCTE 54 §7.8.1.2),
/// read by `tb-ts-verify` from the real output, for an ordinary guide over 95 s (the 30 s EITs
/// fall due three times): when the
/// later EITs fall due together, EIT-0 does not wait behind them for the table budget. (The
/// second walkthrough of 2026-12-08 saw EIT-0 73 ms late, 518 ms after the one before, about
/// once in 30 s: its 450 ms phase meets the 3 s phase of EIT-1 to EIT-3 now and then, and the
/// guide's packets went most overdue first, about 5 ms each from the budget.)
#[test]
fn eit0_keeps_its_interval_when_the_later_eits_fall_due() {
    let programs = 6;
    let mut m = mux(programs, 5_400_000);
    m.set_tables(&tables(programs));
    let (_, _, out) = run_mux(m, programs, 5_400_000, 95, None);
    let bytes: Vec<u8> = out.iter().flat_map(|(_, p)| p.0).collect();
    let report = tb_ts_verify::check(
        &bytes,
        &tb_ts_verify::Options {
            rate: Some(38_800_000.0),
            ..tb_ts_verify::Options::default()
        },
    );
    assert_eq!(
        report.count(tb_ts_verify::Rule::Eit0Interval),
        0,
        "{}",
        report.details()
    );
}

/// A rating system of our own whose RRT is about a kilobyte (A/65 §6.4: one section of at
/// most 1,024 bytes): six transport packets of base tables at once, every 10 s.
fn big_ratings() -> Vec<tb_psip::rating::RatingSystem> {
    use tb_psip::rating::{RatingDimension, RatingSystem, RatingValue};
    let dim = |name: &str| RatingDimension {
        name: name.into(),
        graduated: true,
        values: (1..=6)
            .map(|v| RatingValue {
                abbrev: format!("{name}{v}"),
                text: format!("{name} rating {v}, as defined"),
            })
            .collect(),
    };
    vec![RatingSystem::new(0x10, "Plant ratings", vec![dim("A"), dim("B"), dim("C")]).unwrap()]
}

/// The tables of four programs whose sources `busy` have a busy guide (an event every 3
/// minutes with a description, as an HLS VOD playlist's), the others none, with the RRT of
/// [`big_ratings`]. The first busy source's current event's title is `title`: EIT-0
/// changes with it.
fn busy_tables(
    title: &str,
    busy: &[u16],
    versions: &mut tb_psip::version::Versions,
) -> tb_psip::build::TableSet {
    use tb_psip::gps::{GpsSeconds, LeapSeconds};
    use tb_psip::guide::{Event, Schedule};
    use tb_psip::tables::{EventId, EventLength};
    use tb_psip::text::{Description, Title};
    let carrier = tb_psip::lineup::Carrier::new(0x0102, (1..=4).map(program).collect()).unwrap();
    let leap = LeapSeconds(18);
    let now = GpsSeconds::from_unix(UNIX0, leap).unwrap();
    let schedules: Vec<Schedule> = busy
        .iter()
        .map(|&src| {
            let events = (0..120u32)
                .map(|i| Event {
                    id: EventId::wrapping(i),
                    start: GpsSeconds(now.0 - 3600 + i * 180),
                    length: EventLength::clamped(180),
                    title: Title::new(&if i == 20 && src == busy[0] {
                        title.to_owned()
                    } else {
                        format!("Episode {i} of the series")
                    }),
                    description: Some(Description::new(
                        "An episode of the series, as the playlist says.",
                    )),
                    descriptors: vec![],
                })
                .collect();
            Schedule::new(
                tb_psip::lineup::SourceId::new(src).unwrap(),
                "VOD",
                events,
                leap,
            )
            .0
        })
        .collect();
    tb_psip::build::build_with_ratings(
        &carrier,
        &schedules,
        &tb_psip::build::GuideConfig::default(),
        &big_ratings(),
        now,
        leap,
        versions,
    )
    .unwrap()
}

/// Four programs for `seconds` with [`busy_tables`] of `busy`, a new set every 10 s (and
/// 37 ms, off EIT-0's grid) with the current event's title changed, as `tb-ts-verify` reads
/// the output: the EIT-0 sections' intervals over 500 ms (the count, and the first lines),
/// the table overruns, the base tables' interval findings (PAT, PMT, MGT, CVCT, STT, RRT, the
/// PSIP rate and smoothing buffer), and EIT-0's longest interval, ms.
fn eit0_run(busy: &[u16], seconds: u64) -> (u64, String, u64, u64, u64) {
    let programs = 4;
    let mut versions = tb_psip::version::Versions::new();
    let mut m = mux(programs, 5_400_000);
    m.set_tables(&busy_tables("Episode 20", busy, &mut versions));
    let t0 = m.clock().stc(0).0;
    let mut next = t0 + 10 * 1000 * MS;
    let mut k = 0;
    let (m, r, out) = run_mux_with(m, programs, 5_400_000, seconds, None, |m, now| {
        if now >= next {
            k += 1;
            let t = format!("Episode 20, part {k}");
            m.set_tables(&busy_tables(&t, busy, &mut versions));
            next += 10 * 1000 * MS + 37 * MS;
        }
    });
    let bytes: Vec<u8> = out.iter().flat_map(|(_, p)| p.0).collect();
    let report = tb_ts_verify::check(
        &bytes,
        &tb_ts_verify::Options {
            rate: Some(38_800_000.0),
            ..tb_ts_verify::Options::default()
        },
    );
    let lines: String = report
        .details()
        .lines()
        .filter(|l| l.contains("EIT0-INTERVAL"))
        .take(8)
        .collect::<Vec<_>>()
        .join("\n");
    use tb_ts_verify::Rule as R;
    let base: u64 = [
        R::PatInterval,
        R::PatIntervalTr,
        R::PmtInterval,
        R::PmtIntervalTr,
        R::MgtInterval,
        R::VctInterval,
        R::SttInterval,
        R::RrtInterval,
        R::PsipRate,
        R::PsipSbOverflow,
    ]
    .into_iter()
    .map(|x| report.count(x))
    .sum();
    let eit0 = busy_tables("x", busy, &mut tb_psip::version::Versions::new())
        .tables
        .iter()
        .find(|t| t.kind == tb_psip::build::TableKind::Eit(0))
        .map(|t| t.pid.get())
        .unwrap();
    let gap = r.table_max_gap.get(&(0xCB, eit0)).copied().unwrap_or(0) / MS;
    (
        report.count(R::Eit0Interval),
        lines,
        m.table_overruns(),
        base,
        gap,
    )
}

/// Each section of EIT-0 comes round within 500 ms (A/65 §7.1, recommended; SCTE 54
/// §7.8.1.2), with room to spare, read by `tb-ts-verify` from the real output, on a carrier
/// whose tables keep every period (no overrun): four programs, one with an event every three
/// minutes (an EIT-0 of several packets), a kilobyte RRT every 10 s, a new table set every
/// 10 s that changes EIT-0. Production on nixark, 2026-12-09, a carrier of 4 programs, one of
/// them on an HLS VOD playlist with an event every 3 minutes, `table_overruns=0`: `S4
/// EIT0-INTERVAL ... EIT-0 source 20 section 0: 502.632 ms since the previous one`, every
/// 90 s or so (the RRT's 10 s and EIT-0's 450 ms meet every 90 s). Here, before the fix: 506,
/// 503 and 510 ms in 185 s.
#[test]
fn eit0_keeps_its_interval_beside_a_busy_carousel() {
    let (late, lines, overruns, base, gap) = eit0_run(&[4], 185);
    assert_eq!(overruns, 0, "the tables keep their periods");
    assert_eq!(base, 0, "the base tables keep their intervals");
    assert_eq!(late, 0, "{lines}");
    assert!(gap <= 490, "EIT-0's longest interval: {gap} ms");
}

/// Nixark's carrier 2 as it went on air (the second walkthrough's captures of 2026-12-08,
/// `fixtures/carrier2.tables`): four programs (sources 13, 14, 15 and 20: a UDP input, an
/// HLS live input, the HLS VOD playlist with an event every 3 minutes, a file with long
/// descriptions), no rating system. Every table but the STT (which the mux makes), each
/// section as it was on the wire, the letters of its text blanked (the sizes kept): PAT,
/// four PMTs, MGT, CVCT, EIT-0 to EIT-7 and the event ETTs of EIT-0 to EIT-2, in the order
/// `tb_psip::build` gives them.
fn carrier2_tables() -> tb_psip::build::TableSet {
    use tb_psip::build::{Table, TableKind, TableSet};
    use tb_ts::section::{Kind, Parsed, Section};
    let raw = include_bytes!("fixtures/carrier2.tables");
    let mut tables: Vec<Table> = Vec::new();
    let mut i = 0;
    while i < raw.len() {
        let pid = u16::from_be_bytes([raw[i], raw[i + 1]]);
        let len = usize::from(u16::from_be_bytes([raw[i + 2], raw[i + 3]]));
        let bytes = &raw[i + 4..i + 4 + len];
        i += 4 + len;
        // (the header and body as they were; the CRC is made again, the text was blanked)
        let h = tb_ts::section::Long {
            table_id: tb_ts::section::TableId::new(bytes[0]).unwrap(),
            extension: u16::from_be_bytes([bytes[3], bytes[4]]),
            version: tb_ts::section::Version::new((bytes[5] >> 1) & 0x1F),
            current: bytes[5] & 1 != 0,
            number: bytes[6],
            last: bytes[7],
        };
        let body = &bytes[8..len - 4];
        let (kind, sk) = match bytes[0] {
            0x00 => (TableKind::Pat, Kind::Psi),
            0x02 => (
                TableKind::Pmt(tb_psip::lineup::ProgramNumber::new(h.extension).unwrap()),
                Kind::Psi,
            ),
            0xC7 => (TableKind::Mgt, Kind::Private),
            0xC9 => (TableKind::Cvct, Kind::Private1024),
            0xCB => (TableKind::Eit((pid - 0x1D19) as u8), Kind::Private),
            0xCC => (TableKind::EventEtt((pid - 0x1E19) as u8), Kind::Private),
            t => panic!("table_id {t:#x}"),
        };
        let section = Section::long(sk, h, body).unwrap();
        assert!(Parsed::parse(section.bytes()).is_ok());
        let pid = tb_ts::Pid::new(pid).unwrap();
        match tables.iter_mut().find(|t| t.pid == pid && t.kind == kind) {
            Some(t) => t.sections.push(section),
            None => tables.push(Table {
                pid,
                kind,
                version: h.version,
                sections: vec![section],
            }),
        }
    }
    // (the order of `tb_psip::build`: PAT, PMTs, MGT, CVCT, then each EIT with its ETT)
    let rank = |k: TableKind| match k {
        TableKind::Pat => (0, 0),
        TableKind::Pmt(n) => (1, u32::from(n.get())),
        TableKind::Mgt => (2, 0),
        TableKind::Cvct => (3, 0),
        TableKind::Eit(k) => (4, 2 * u32::from(k)),
        TableKind::EventEtt(k) => (4, 2 * u32::from(k) + 1),
        TableKind::Rrt(_) => (5, 0),
    };
    tables.sort_by_key(|t| rank(t.kind));
    TableSet {
        tables,
        skipped: tb_psip::build::Skipped::default(),
    }
}

/// `set` across a boundary of the guide's 3-hour windows (A/65 §5, §6.5; Annex D.9): each EIT
/// and ETT stays on its PID, one window earlier (EIT-1 becomes EIT-0, ...), the EIT-0 and ETT-0
/// of the window that ended leave, a new last window comes on the next PIDs (here a copy of
/// the last), and the MGT says so in its next version.
fn after_a_window_boundary(set: &tb_psip::build::TableSet) -> tb_psip::build::TableSet {
    use tb_psip::build::{Table, TableKind, TableSet};
    use tb_psip::tables::{MgtEntry, TableType, mgt};
    let mut tables: Vec<Table> = Vec::new();
    let last_eit = set
        .tables
        .iter()
        .filter_map(|t| match t.kind {
            TableKind::Eit(k) => Some(k),
            _ => None,
        })
        .max()
        .unwrap();
    for t in &set.tables {
        match t.kind {
            TableKind::Eit(0) | TableKind::EventEtt(0) => {}
            TableKind::Eit(k) => tables.push(Table {
                kind: TableKind::Eit(k - 1),
                ..t.clone()
            }),
            TableKind::EventEtt(k) => tables.push(Table {
                kind: TableKind::EventEtt(k - 1),
                ..t.clone()
            }),
            _ => tables.push(t.clone()),
        }
        if t.kind == TableKind::Eit(last_eit) {
            tables.push(Table {
                pid: tb_ts::Pid::new(t.pid.get() + 1).unwrap(),
                ..t.clone()
            });
        }
    }
    let entries: Vec<MgtEntry> = tables
        .iter()
        .filter_map(|t| {
            let table_type = match t.kind {
                TableKind::Cvct => TableType::CvctCurrent,
                TableKind::Eit(k) => TableType::Eit(k),
                TableKind::EventEtt(k) => TableType::EventEtt(k),
                _ => return None,
            };
            Some(MgtEntry {
                table_type,
                pid: t.pid,
                version: t.version,
                number_bytes: t.bytes(),
            })
        })
        .collect();
    let old = set
        .tables
        .iter()
        .find(|t| t.kind == TableKind::Mgt)
        .unwrap();
    let section = mgt(&entries, old.version.next()).unwrap();
    for t in tables.iter_mut().filter(|t| t.kind == TableKind::Mgt) {
        t.version = old.version.next();
        t.sections = vec![section.clone()];
    }
    TableSet {
        tables,
        skipped: tb_psip::build::Skipped::default(),
    }
}

/// What [`carrier2_run`] finds: EIT-0's intervals over 500 ms (the count, the first lines),
/// the overruns, the base tables' interval findings, EIT-0's longest interval (ms).
type Carrier2Run = (u64, String, u64, u64, u64);

/// Nixark's carrier 2 ([`carrier2_tables`]) for `seconds`, the table set given again every
/// 10 s as the table thread does, across a boundary of the guide's windows at 20 s and
/// `phase` ms ([`after_a_window_boundary`]), as `tb-ts-verify` reads it: the EIT-0
/// intervals over 500 ms (the count and the first lines), the table overruns, the base tables'
/// interval findings, and EIT-0's longest interval after the boundary, ms.
fn carrier2_run(phase: u64, seconds: u64) -> Carrier2Run {
    let programs = 4;
    let before = carrier2_tables();
    let after = after_a_window_boundary(&before);
    let eit0 = after
        .tables
        .iter()
        .find(|t| t.kind == tb_psip::build::TableKind::Eit(0))
        .map(|t| t.pid.get())
        .unwrap();
    let mut m = mux(programs, 5_400_000);
    m.set_tables(&before);
    let t0 = m.clock().stc(0).0;
    let boundary = t0 + (20 * 1000 + phase) * MS;
    let mut next = t0 + (10 * 1000 + phase) * MS;
    let (m, _, out) = run_mux_with(m, programs, 5_400_000, seconds, None, |m, now| {
        if now >= next {
            m.set_tables(if now >= boundary { &after } else { &before });
            next += 10 * 1000 * MS;
        }
    });
    // (EIT-0's longest interval after the boundary, on its new PID)
    let from = out
        .iter()
        .position(|(n, _)| m.clock().stc(*n).0 >= boundary + 1000 * MS)
        .unwrap();
    let video: Vec<u16> = (1..=programs).map(|i| 0x30 + 0x10 * (i - 1) + 1).collect();
    let audio: Vec<u16> = (1..=programs).map(|i| 0x30 + 0x10 * (i - 1) + 4).collect();
    let r = check(m.clock(), &out[from..], &video, &audio);
    let bytes: Vec<u8> = out.iter().flat_map(|(_, p)| p.0).collect();
    let report = tb_ts_verify::check(
        &bytes,
        &tb_ts_verify::Options {
            rate: Some(38_800_000.0),
            ..tb_ts_verify::Options::default()
        },
    );
    let lines: String = report
        .details()
        .lines()
        .filter(|l| l.contains("EIT0-INTERVAL"))
        .take(4)
        .collect::<Vec<_>>()
        .join("\n");
    use tb_ts_verify::Rule as R;
    let base: u64 = [
        R::PatInterval,
        R::PatIntervalTr,
        R::PmtInterval,
        R::PmtIntervalTr,
        R::MgtInterval,
        R::VctInterval,
        R::SttInterval,
        R::PsipRate,
        R::PsipSbOverflow,
    ]
    .into_iter()
    .map(|x| report.count(x))
    .sum();
    let gap = r.table_max_gap.get(&(0xCB, eit0)).copied().unwrap_or(0) / MS;
    (
        report.count(R::Eit0Interval),
        lines,
        m.table_overruns(),
        base,
        gap,
    )
}

/// Each section of EIT-0 comes round within 500 ms, with room to spare (SCTE 54 §7.8.1.2;
/// A/65 §7.1, recommended), on nixark's carrier 2 as it went on air ([`carrier2_tables`])
/// across a boundary of the guide's windows ([`carrier2_run`]) at twelve phases of EIT-0's
/// 450 ms, 40 s of stream each (the boundary at 20 s; the first meeting of EIT-0 with the
/// guide's tables that fall due together comes about 10 s after it, the next 90 s later); the
/// base tables keep their intervals and nothing overruns. Production, 2026-12-09, this
/// carrier: `S4 EIT0-INTERVAL ... EIT-0 source 15 section 0: 502.632 ms`, and the same for
/// source 20 (the last two sections of the instance), at 03:00:01 UTC and then every 90 s or
/// so until 03:07 (03:00 is a window boundary), with `table_overruns=0`. Before the fix of
/// `Class::GuideNow`'s credit: 500.2 ms at +111 ms (source 20), 30.6 s and 120.6 s in.
#[test]
fn eit0_keeps_its_interval_on_carrier_2() {
    let runs: Vec<(u64, Carrier2Run)> = std::thread::scope(|s| {
        let all: Vec<_> = (0..12u64)
            .map(|k| s.spawn(move || (k * 37, carrier2_run(k * 37, 40))))
            .collect();
        all.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let mut worst = 0;
    for (phase, (late, lines, overruns, base, gap)) in runs {
        eprintln!("carrier 2, boundary at +{phase} ms: EIT-0's longest interval {gap} ms");
        assert_eq!(overruns, 0, "+{phase} ms: the tables keep their periods");
        assert_eq!(base, 0, "+{phase} ms: the base tables keep their intervals");
        assert_eq!(late, 0, "+{phase} ms: {lines}");
        worst = worst.max(gap);
    }
    assert!(worst <= 490, "EIT-0's longest interval: {worst} ms");
}

#[test]
fn two_programs_twenty_seconds() {
    let dump = std::env::var("TB_MUX_DUMP").ok();
    let (m, r) = run(2, 8_000_000, 20, dump.as_deref());
    assert_eq!(r.cc_errors, 0);
    assert_eq!(r.pcr_wrong, 0);
    assert_eq!(r.crc_errors, 0);
    assert_eq!((r.pes_late, r.pes_early), (0, 0), "{r:?}");
    for (pid, g) in &r.pcr_max_gap {
        assert!(*g <= 31 * MS, "PCR gap {} ms on {pid:#x}", g / MS);
    }
    for ((tid, pid), g) in &r.table_max_gap {
        let max = match tid {
            0x00 => 100,
            0x02 => 400,
            0xC7 => 150,
            0xC9 => 400,
            0xCD => 1100,
            0xCB => 3100,
            _ => 100_000,
        };
        assert!(*g <= max * MS, "table {tid:#x} on {pid:#x}: {} ms", g / MS);
    }
    for i in 0..2 {
        let s = m.program_stats(tb_mux::ProgramKey(i as u32)).unwrap();
        assert_eq!((s.video_dropped, s.audio_dropped), (0, 0));
        // 20 s minus the start-up delay.
        assert!(s.video_aus > 500, "{s:?}");
        assert!(s.audio_aus > 550, "{s:?}");
    }
    assert_eq!(m.table_overruns(), 0);
    // Constant rate: every slot was produced; nulls fill the rest.
    assert!(r.nulls > 0);
}

#[test]
fn six_programs_near_capacity() {
    // 6 × 5.4 Mbit/s of video plus audio and tables: close to the 38.8 Mbit/s carrier.
    let (m, r) = run(6, 5_400_000, 6, None);
    assert_eq!(
        (r.cc_errors, r.pcr_wrong, r.pes_late, r.pes_early),
        (0, 0, 0, 0),
        "{r:?}"
    );
    for i in 0..6 {
        let s = m.program_stats(tb_mux::ProgramKey(i as u32)).unwrap();
        assert_eq!((s.video_dropped, s.audio_dropped), (0, 0), "{s:?}");
    }
}

#[test]
fn starved_encoder_keeps_pcr_and_tables() {
    // No access units at all: PCR-only packets, tables, nulls; nothing else.
    let mut m = mux(1, 4_000_000);
    let mut out = Vec::new();
    for _ in 0..(38_800_000 / 1504 * 2) {
        out.push(m.next_slot());
    }
    let r = check(m.clock(), &out, &[0x31], &[0x34]);
    assert_eq!((r.cc_errors, r.pcr_wrong), (0, 0));
    assert!(r.pcr_max_gap[&0x31] <= 31 * MS);
    assert!(
        m.program_stats(tb_mux::ProgramKey(0))
            .unwrap()
            .pcr_only_packets
            > 60
    );
}

#[test]
fn late_access_units_drop_to_the_next_key_frame() {
    let mut m = mux(1, 4_000_000);
    let now = m.clock().stc(0).0;
    let mut v = FakeVideo {
        t0: now + FRAME,
        coded: 0,
        es_bps: 4_000_000,
    };
    // The first GOP is due almost at once: too late at 4 Mbit/s for the I picture.
    for _ in 0..30 {
        m.push_video(tb_mux::ProgramKey(0), v.next_au()).unwrap();
    }
    for _ in 0..(38_800_000 / 1504 * 2) {
        m.next_slot();
    }
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert!(s.video_dropped >= 1);
    // Dropping stops at the second GOP's key frame, which arrives in time.
    assert!(s.video_aus >= 1, "{s:?}");
}

#[test]
fn skip_keeps_pcr_exact() {
    let mut m = mux(1, 4_000_000);
    let mut out = Vec::new();
    for _ in 0..1000 {
        out.push(m.next_slot());
    }
    m.skip_to(5000);
    for _ in 0..1000 {
        out.push(m.next_slot());
    }
    let r = check(m.clock(), &out, &[0x31], &[0x34]);
    assert_eq!((r.cc_errors, r.pcr_wrong), (0, 0));
    assert_eq!(m.stats().skipped, 4000);
}

/// A program stepped to another format: one GOP under the High-level parameters, a gap of the
/// new buffer delay and more, then a GOP whose first access unit carries the Main-level ones.
/// Everything is delivered, nothing is dropped, the new parameters apply once, and no access
/// unit of the new stream enters the buffer before its `DTS − D` of the new delay, nor before
/// the old stream's last picture is decoded.
#[test]
fn a_stream_in_another_format_starts_under_its_own_parameters() {
    use tb_mux::VideoReconfig;
    let mut m = mux(1, 8_000_000);
    let now = m.clock().stc(0).0;
    let mut old = FakeVideo {
        t0: now + D,
        coded: 0,
        es_bps: 8_000_000,
    };
    let mut last_old_dts = 0;
    for _ in 0..15 {
        let au = old.next_au();
        last_old_dts = au.dts.0;
        m.push_video(tb_mux::ProgramKey(0), au).unwrap();
    }
    let d_new = 12_420_000; // 0.46 s
    let gap = d_new + 3 * FRAME;
    let mut new = FakeVideo {
        t0: last_old_dts + gap,
        coded: 0,
        es_bps: 4_000_000,
    };
    let first_new_dts = new.t0;
    for k in 0..15 {
        let mut au = new.next_au();
        if k == 0 {
            au.reconfig = Some(VideoReconfig {
                rx_bps: 18_000_000,
                buffer_delay: d_new,
                rate_bps: Some(tb_mux::ts_rate_for(4_000_000, 30_000, 1001, 30)),
                codec: tb_mux::VideoCodec::Mpeg2,
                mb: None,
                not_before: None,
                before_last: None,
            });
        }
        m.push_video(tb_mux::ProgramKey(0), au).unwrap();
    }
    // Run until both GOPs are out, noting when each PES starts on the video PID.
    let starts = pes_starts(&mut m, 3);
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert_eq!(
        (s.video_aus, s.video_dropped, s.reconfigs),
        (30, 0, 1),
        "{s:?}"
    );
    // (the STC here is far below the 33-bit wrap of the 90 kHz clock)
    // (a DTS read back is in 90 kHz units: up to 299 ticks below the 27 MHz value)
    let news: Vec<_> = starts
        .iter()
        .filter(|(_, dts)| *dts + 300 > first_new_dts)
        .collect();
    assert_eq!(news.len(), 15);
    for &&(at, dts) in &news {
        assert!(
            at + d_new >= dts,
            "a new AU (DTS {dts}) entered {} ticks early",
            dts - d_new - at
        );
        assert!(
            at >= last_old_dts,
            "a new AU entered before the old stream's last DTS"
        );
    }
}

/// Runs the mux for `seconds` (at 38.8 Mbit/s) and notes when each PES starts on PID 0x31:
/// (slot STC, DTS), both in 27 MHz ticks.
fn pes_starts(m: &mut tb_mux::Mux, seconds: u64) -> Vec<(u64, u64)> {
    let mut starts = Vec::new();
    for _ in 0..(38_800_000 / 1504 * seconds) {
        let (n, p) = m.next_slot();
        let b = &p.0;
        let pid = (u16::from(b[1] & 0x1F) << 8) | u16::from(b[2]);
        if pid == 0x31 && b[1] & 0x40 != 0 {
            let afc = (b[3] >> 4) & 3;
            let off = if afc == 3 { 5 + usize::from(b[4]) } else { 4 };
            let h = &b[off..];
            if h[..3] == [0, 0, 1] && h[7] & 0x80 != 0 {
                // the DTS follows the PTS; without one it equals the PTS
                let t = if h[7] & 0x40 != 0 {
                    &h[14..19]
                } else {
                    &h[9..14]
                };
                let dts = (u64::from(t[0] >> 1 & 7) << 30)
                    | (u64::from(t[1]) << 22)
                    | (u64::from(t[2] >> 1) << 15)
                    | (u64::from(t[3]) << 7)
                    | u64::from(t[4] >> 1);
                starts.push((m.clock().stc(n).0, dts * 300));
            }
        }
    }
    starts
}

/// A splice with a short gap (SPEC §12.1): the new stream's first DTS five frame periods after
/// the old stream's last, its delivery held until the old stream's last DTS (`not_before`).
/// Nothing is dropped, no byte of the new stream is sent before the old stream's last access
/// unit has left the buffer, and each new access unit still starts no earlier than its
/// `DTS − D`.
#[test]
fn a_new_stream_waits_for_not_before() {
    use tb_mux::VideoReconfig;
    use tb_ts::Stc;
    let mut m = mux(1, 4_000_000);
    let now = m.clock().stc(0).0;
    let mut old = FakeVideo {
        t0: now + D,
        coded: 0,
        es_bps: 4_000_000,
    };
    let mut last_old_dts = 0;
    for _ in 0..15 {
        let au = old.next_au();
        last_old_dts = au.dts.0;
        m.push_video(tb_mux::ProgramKey(0), au).unwrap();
    }
    let mut new = FakeVideo {
        t0: last_old_dts + 5 * FRAME,
        coded: 0,
        es_bps: 4_000_000,
    };
    let first_new_dts = new.t0;
    for k in 0..15 {
        let mut au = new.next_au();
        if k == 0 {
            au.reconfig = Some(VideoReconfig {
                rx_bps: 18_000_000,
                buffer_delay: D,
                rate_bps: Some(tb_mux::ts_rate_for(4_000_000, 30_000, 1001, 30)),
                codec: tb_mux::VideoCodec::Mpeg2,
                mb: None,
                not_before: Some(Stc(last_old_dts)),
                before_last: None,
            });
        }
        m.push_video(tb_mux::ProgramKey(0), au).unwrap();
    }
    let starts = pes_starts(&mut m, 3);
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert_eq!((s.video_aus, s.video_dropped), (30, 0), "{s:?}");
    let news: Vec<_> = starts
        .iter()
        .filter(|(_, dts)| *dts + 300 > first_new_dts)
        .collect();
    assert_eq!(news.len(), 15);
    // without the hold the first would start D before its DTS, long before the old one ends
    assert!(news[0].0 >= last_old_dts && news[0].0 < last_old_dts + FRAME);
    for &&(at, dts) in &news {
        assert!(at >= last_old_dts, "a new AU entered before not_before");
        assert!(at + D >= dts, "a new AU entered before DTS − D");
    }
    // the switch report: the old stream's last five, the new one's first five, as they left
    let reports = m.take_switch_reports();
    assert_eq!(reports.len(), 1, "{reports:?}");
    let r = &reports[0];
    assert_eq!((r.old.len(), r.new.len()), (5, 5));
    assert_eq!(r.old[4].dts.0, last_old_dts);
    assert_eq!(r.new[0].dts.0, first_new_dts);
    assert_eq!(r.new[0].first.0, news[0].0);
    assert!(
        r.new
            .iter()
            .chain(&r.old)
            .all(|a| a.lead() > 0 && a.entry_lead() > a.lead())
    );
    assert_eq!(r.not_before, Some(Stc(last_old_dts)));
    assert_eq!(r.buffer_delay, (D, D));
    assert!(m.take_switch_reports().is_empty());
    assert!(m.take_dts_margin(tb_mux::ProgramKey(0)).is_some());
    assert_eq!(m.take_dts_margin(tb_mux::ProgramKey(0)), None);
}

/// Programs at different rates that together fill the video pool, as a statmux leaves them.
fn uneven(depth: u64, rates: &[u64], seconds: u64) -> tb_mux::Mux {
    use tb_mux::*;
    use tb_ts::Pid;
    let n = rates.len() as u16;
    let programs = rates
        .iter()
        .enumerate()
        .map(|(i, &es)| {
            let base = 0x30 + 0x10 * i as u16;
            ProgramConfig {
                key: tb_mux::ProgramKey(i as u32),
                number: i as u16 + 1,
                video: VideoConfig {
                    pid: Pid::new(base + 1).unwrap(),
                    rx_bps: 96_000_000,
                    rate_bps: ts_rate_for(es, 30_000, 1001, 30),
                    buffer_delay: D,
                    es_priority_on_key: false,
                    codec: tb_mux::VideoCodec::Mpeg2,
                    mb: None,
                },
                audio: vec![AudioConfig::ac3(Pid::new(base + 4).unwrap())],
                pcr_interval: 30 * MS,
            }
        })
        .collect();
    let mut m = Mux::new(MuxConfig {
        rate: TsRate::DEFAULT,
        stc0: Stc(1_000_000_000),
        programs,
        periods: Periods::default(),
        stt: Some(SttConfig {
            leap: tb_psip::gps::LeapSeconds(18),
            dst: tb_psip::gps::DstRule::Us,
        }),
        queue_limit: 64,
        token_depth: depth,
    })
    .unwrap();
    m.set_tables(&tables(n));
    m.set_wall_clock(WallClock {
        stc: 1_000_000_000,
        unix_nanos: i128::from(UNIX0) * 1_000_000_000,
    });
    let t0 = m.clock().stc(0).0 + 600 * MS;
    // Encoders that use their buffers: a key frame of 0.4 s of rate (it must go in D = 0.5 s),
    // the 14 pictures after it share 0.09 s of rate.
    struct Tight {
        t0: u64,
        coded: u64,
        es_bps: u64,
    }
    impl Tight {
        fn next_au(&mut self) -> VideoAu {
            let j = self.coded;
            self.coded += 1;
            let key = j.is_multiple_of(15);
            let bits = if key {
                self.es_bps * 40 / 100
            } else {
                self.es_bps * 9 / 100 / 14
            };
            let t = self.t0 + j * FRAME;
            VideoAu {
                data: vec![(j & 0xFF) as u8; (bits / 8) as usize],
                pts: Stc(t),
                dts: Stc(t),
                keyframe: key,
                reconfig: None,
                max_bps: None,
            }
        }
    }
    let mut vids: Vec<Tight> = rates
        .iter()
        .enumerate()
        .map(|(i, &es)| Tight {
            t0: t0 + i as u64 * 3 * FRAME,
            coded: 0,
            es_bps: es,
        })
        .collect();
    let mut pending: Vec<Option<VideoAu>> = vec![None; rates.len()];
    let mut audio_next: Vec<u64> = vec![t0; rates.len()];
    for _ in 0..seconds * 38_800_000 / 1504 {
        let now = m.clock().stc(m.slot()).0;
        for (i, v) in vids.iter_mut().enumerate() {
            loop {
                let au = pending[i].take().unwrap_or_else(|| v.next_au());
                if au.dts.0 > now + D + 2 * FRAME {
                    pending[i] = Some(au);
                    break;
                }
                m.push_video(tb_mux::ProgramKey(i as u32), au).unwrap();
            }
            while audio_next[i] < now + 100 * MS {
                m.push_audio(
                    tb_mux::ProgramKey(i as u32),
                    tb_ts::Pid::new(0x34 + 0x10 * i as u16).unwrap(),
                    AudioAu {
                        data: vec![0x0B; 1536],
                        pts: Stc(audio_next[i]),
                        reconfig: None,
                    },
                )
                .unwrap();
                audio_next[i] += AC3;
            }
        }
        m.next_slot();
    }
    m
}

#[test]
fn uneven_programs_filling_the_pool_lose_nothing() {
    let rates = [10_500_000, 6_500_000, 3_000_000, 9_500_000, 5_000_000];
    let m = uneven(4, &rates, 30);
    for i in 0..rates.len() {
        let s = m.program_stats(tb_mux::ProgramKey(i as u32)).unwrap();
        assert_eq!((s.video_dropped, s.audio_dropped), (0, 0), "{i}: {s:?}");
    }
}

/// A/65 §6.1: the STT's daylight_saving field follows the rule the mux has now. A rule
/// changed while the mux runs (a reload's `[guide] daylight_saving`) is in the next STT,
/// and every STT after it; the STTs before it keep the rule they were made with. On a day
/// of daylight saving time in the US: DS_status 1 by the US rule, 0 with none.
#[test]
fn the_stt_takes_a_new_daylight_saving_rule() {
    // 2026-07-02, daylight saving time in the US
    const SUMMER: i64 = 1_783_000_000;
    let mut m = mux(1, 2_000_000);
    m.set_wall_clock(tb_mux::WallClock {
        stc: m.clock().stc(m.slot()).0,
        unix_nanos: i128::from(SUMMER) * 1_000_000_000,
    });
    // DS_status of each STT in `seconds` of output
    let stts = |m: &mut tb_mux::Mux, seconds: u64| {
        let mut ds = Vec::new();
        for _ in 0..seconds * 38_800_000 / 1504 {
            let (_, p) = m.next_slot();
            let b = &p.0;
            let pid = (u16::from(b[1] & 0x1F) << 8) | u16::from(b[2]);
            if pid != 0x1FFB || b[1] & 0x40 == 0 {
                continue;
            }
            let at = if b[3] & 0x20 != 0 {
                5 + usize::from(b[4])
            } else {
                4
            };
            let s = &b[at + 1 + usize::from(b[at])..];
            if s[0] == 0xCD {
                ds.push(s[14] >> 7);
            }
        }
        ds
    };
    let before = stts(&mut m, 3);
    m.set_dst(tb_psip::gps::DstRule::None);
    let after = stts(&mut m, 3);
    assert!(
        before.len() >= 2 && after.len() >= 2,
        "{before:?} {after:?}"
    );
    assert!(before.iter().all(|&d| d == 1), "the US rule: {before:?}");
    assert!(after.iter().all(|&d| d == 0), "no rule: {after:?}");
}
