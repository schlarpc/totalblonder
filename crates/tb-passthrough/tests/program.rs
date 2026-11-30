//! A program whose video never passes and whose sound does: the program's map
//! ([`ProgramMap`]) is the decoded pictures' (the input's mapper), the audio gate anchors on
//! it and keeps its anchor while the map wanders within the lip-sync window.
#![allow(clippy::unwrap_used, clippy::print_stdout, reason = "tests")]

mod common;

use common::*;
use tb_media::{CodecId, Packet, Rational, StreamIndex};
use tb_passthrough::{
    AudioGate, AudioSwitch, Cause, FRAME_TICKS, InputMap, MapSource, Mode, ProgramMap, VideoGate,
};
use tb_timeline::Ticks27;

const MS: i64 = 27_000;

/// What the input's mapper says at `now` (27 MHz): input time `i` (27 MHz) is shown
/// `offset(now)` later. `None` before the decoder side has its first picture.
type Mapper = fn(i64) -> Option<i64>;

struct Run {
    video: Log,
    audio: ALog,
    vg: VideoGate,
    ag: AudioGate,
    /// (now, sync) while the track passed.
    sync: Vec<(i64, i64)>,
}

/// `secs` of a producer on our clock: tiny MPEG-2 groups of `frames` pictures at 59.94 Hz and
/// AC-3 stereo frames, both arriving 100 ms after their time; the program's map updated
/// every 10 ms from the video gate and `mapper`, as the server does.
fn program(secs: i64, frames: u16, mapper: Mapper) -> Run {
    let spec = GroupSpec {
        seq: Seq::tiny(),
        frames,
        ..GroupSpec::default()
    };
    let per = i64::from(frames) * P5994;
    let groups = (secs * HZ / per + 1) as usize;
    let gs: Vec<_> = (0..groups)
        .map(|k| m2v_group(&spec, (k * usize::from(frames)) as u32))
        .collect();
    let sent = produce_m2v(&gs, P5994, 0.0, HZ / 10);
    let ac3 = ac3_frames(16);
    let n_audio = (secs * HZ / FRAME_TICKS) as usize;
    // (arrival, video?, index)
    let mut order: Vec<(i64, bool, usize)> = sent
        .iter()
        .enumerate()
        .map(|(i, s)| (s.arrival, true, i))
        .chain((0..n_audio).map(|k| (k as i64 * FRAME_TICKS + HZ / 10, false, k)))
        .collect();
    order.sort();
    let mut vg = VideoGate::new("video", target_tiny(), cfg()).unwrap();
    let mut ag = AudioGate::new("audio.1", audio_target(), cfg()).unwrap();
    vg.start(
        Ticks27(0),
        &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
    );
    let mut a_info = info(CodecId::Ac3, Rational::MPEG_90K, Vec::new());
    a_info.index = StreamIndex(2);
    ag.start(Ticks27(0), &a_info);
    let mut map = ProgramMap::new();
    let mut r = Run {
        video: Log::default(),
        audio: ALog::default(),
        vg,
        ag,
        sync: Vec::new(),
    };
    let mut latest_in = 0i64;
    let mut next_tick = 0i64;
    for (arrival, video, i) in order {
        while next_tick <= arrival {
            let now = next_tick;
            r.vg.tick(Ticks27(now));
            let decoded = mapper(now).map(|o| InputMap {
                input: latest_in,
                output: Ticks27(latest_in + o),
            });
            let m = map.update(Some(&r.vg), decoded);
            r.vg.set_map(map.pin());
            r.ag.set_map(m);
            r.video.drain(now, &mut r.vg);
            r.audio.drain(&mut r.ag);
            if r.ag.mode() == Mode::Passing
                && let Some(e) = r.ag.status().sync
            {
                r.sync.push((now, e.0));
            }
            next_tick += 10 * MS;
        }
        let p = if video {
            let s = &sent[i];
            latest_in = latest_in.max(s.pts * 300);
            Packet {
                stream: StreamIndex(1),
                pts: Some(s.pts),
                dts: Some(s.dts),
                duration: None,
                keyframe: false,
                data: s.data.clone(),
            }
        } else {
            let pts = i as i64 * FRAME_TICKS / 300;
            latest_in = latest_in.max(pts * 300);
            Packet {
                stream: StreamIndex(2),
                pts: Some(pts),
                dts: Some(pts),
                duration: None,
                keyframe: true,
                data: ac3[i % ac3.len()].clone(),
            }
        };
        r.vg.push(Ticks27(arrival), &p, Ticks27(arrival), false);
        r.ag.push(Ticks27(arrival), &p, Ticks27(arrival), false);
        r.video.drain(arrival, &mut r.vg);
        r.audio.drain(&mut r.ag);
    }
    assert_eq!(map.source(), Some(MapSource::Decoded));
    r
}

fn audio_target() -> tb_passthrough::AudioTarget {
    tb_passthrough::AudioTarget {
        codec: tb_passthrough::AudioCodec::Ac3,
        max_bps: 192_000,
        layout: tb_passthrough::Layout::Stereo,
        dialnorm: tb_passthrough::DialnormPolicy::Exactly(24),
        service: tb_ac3::broadcast::ServiceType::DigitalTelevision,
        origin: Ticks27(0),
        lead: Ticks27::from_ms(40),
        described: tb_passthrough::Described {
            rate: tb_passthrough::DescribedRate::AtMost(448_000),
            bsmod: 0,
            channels: tb_passthrough::DescribedChannels::AtMost(6),
        },
    }
}

/// The decoder side's first picture 2.5 s in; then 4.1 s from input time to air, the map
/// wandering 8 ms either way as a following mapper does (100 to 150 s earlier, 200 to 250 s
/// later), and 60 ms earlier from 250 s on (a step beyond the lip-sync window).
fn wandering(now: i64) -> Option<i64> {
    let t = now / HZ;
    let o = 4_100 * MS;
    match t {
        ..=2 => None,
        100..150 => Some(o - 8 * MS),
        200..250 => Some(o + 8 * MS),
        250.. => Some(o - 60 * MS),
        _ => Some(o),
    }
}

#[test]
fn sound_passes_on_the_decoded_map_while_the_video_is_refused_forever() {
    // 90 pictures a group, 1.5 s: every group refused (PT-GROUP-DURATION)
    let r = program(300, 90, wandering);
    assert_ne!(r.vg.mode(), Mode::Passing);
    assert!(r.video.released.is_empty());
    assert!(r.vg.map().is_none(), "the video gate never had a run");
    assert!(
        r.video.rules().iter().any(|x| x == "PT-GROUP-DURATION"),
        "{:?}",
        r.video.rules()
    );
    // in after the hysteresis, out once at the 60 ms step, in again after the resume
    let s = &r.audio.switches;
    assert_eq!(s.len(), 3, "{s:?}");
    let AudioSwitch::ToPassthrough { at: first } = s[0] else {
        panic!("{s:?}")
    };
    // (on air 4.1 s after its input time: compliant from 0 s, 10 s of hysteresis)
    assert!(
        (14 * HZ..16 * HZ).contains(&first.0),
        "{}",
        first.0 as f64 / HZ as f64
    );
    let AudioSwitch::ToEncoder { at: out } = s[1] else {
        panic!("{s:?}")
    };
    assert!(
        (254 * HZ..256 * HZ).contains(&out.0),
        "{}",
        out.0 as f64 / HZ as f64
    );
    let slips: Vec<_> = r
        .audio
        .events
        .iter()
        .filter(|e| e.cause == Cause::Slip)
        .collect();
    assert_eq!(slips.len(), 1);
    assert_eq!(slips[0].reasons[0].rule.id, "PT-A-SYNC");
    assert_eq!(r.ag.mode(), Mode::Passing);
    // within the lip-sync window all the time it passed: 15 ms ahead, 45 ms behind
    let (lo, hi) = r.sync.iter().fold((i64::MAX, i64::MIN), |(a, b), (_, e)| {
        (a.min(*e), b.max(*e))
    });
    println!(
        "sync while passing: {:.1} to {:.1} ms",
        lo as f64 / MS as f64,
        hi as f64 / MS as f64
    );
    assert!(lo >= -15 * MS && hi <= 45 * MS, "{lo} {hi}");
    // the passed frames are the input's, on the 32 ms grid
    assert!(r.audio.released.len() > 8000);
    assert!(r.audio.released.iter().all(|f| f.pts.0 % FRAME_TICKS == 0));
}
