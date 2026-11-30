//! An `auto` E-AC-3 track through the server's own parts, as the offline runtime drives them
//! (one step of process time at a time): the audio thread's track, fed a live source that is
//! 5.1, then stereo, then mono, then 5.1; the table thread's rebuild; the carrier's queue and
//! mux. The mode changes with the frame and the PMT with it (SPEC §7.8, §8.3).
//!
//! What is checked on the carrier's packets: every frame's acmod is the one the PMT in force
//! says when the frame's first packet arrives; each new PMT goes after the last frame of the
//! old mode and is valid before the first byte of the new mode; the PMT version goes up by
//! one per switch; `tb-ts-verify` finds nothing at S1 to S3; and, with ffmpeg on the path,
//! ffmpeg decodes the track strictly and ffprobe sees the channel counts change with the
//! frames. The video is synthetic H.264 (an access unit delimiter, parameter sets and one
//! slice of filler) that the checker accepts.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    reason = "tests"
)]

use std::sync::mpsc::SyncSender;

use tb_audio::layout::InputLayout;
use tb_audio::pipeline::InputFormat;
use tb_audio::resample::InputRate;
use tb_mux::VideoAu;
use tb_psip::version::Versions;
use tb_ts::Stc;
use totalblonder::audio::{FRAME_TICKS, Kernels, LiveAudio, Track};
use totalblonder::carrier::{CarrierMsg, CarrierState, mux_config};
use totalblonder::on_air::{CarrierTables, TrackSwitch};
use totalblonder::tables::{TableTarget, rebuild};
use totalblonder::time::HZ;

const UNIX0: i64 = 1_795_660_000;
/// 1001/30000 s.
const VIDEO_FRAME: u64 = 900_900;

/// Bits most significant first, with emulation prevention at the end.
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    acc: u8,
    n: u32,
}

impl Bits {
    fn put(&mut self, v: u64, bits: u32) {
        for i in (0..bits).rev() {
            self.acc = (self.acc << 1) | ((v >> i) & 1) as u8;
            self.n += 1;
            if self.n == 8 {
                self.out.push(self.acc);
                self.acc = 0;
                self.n = 0;
            }
        }
    }
    fn ue(&mut self, v: u64) {
        let x = v + 1;
        let len = 64 - x.leading_zeros();
        self.put(0, len - 1);
        self.put(x, len);
    }
    fn finish(mut self) -> Vec<u8> {
        self.put(1, 1);
        while self.n != 0 {
            self.put(0, 1);
        }
        let mut out = Vec::new();
        let mut zeros = 0;
        for b in self.out {
            if zeros >= 2 && b <= 3 {
                out.push(3);
                zeros = 0;
            }
            zeros = if b == 0 { zeros + 1 } else { 0 };
            out.push(b);
        }
        out
    }
}

/// An SPS of `profile` and `level`, 1920 × 1080 progressive, VUI timing for 29.97 Hz.
fn sps(profile: u8, level: u8) -> Vec<u8> {
    let mut b = Bits::default();
    b.put(u64::from(profile), 8);
    b.put(0, 8);
    b.put(u64::from(level), 8);
    b.ue(0);
    if profile == 100 {
        b.ue(1);
        b.ue(0);
        b.ue(0);
        b.put(0, 2);
    }
    b.ue(0);
    b.ue(2);
    b.ue(1);
    b.put(0, 1);
    b.ue(119);
    b.ue(67);
    b.put(0b111, 3);
    for v in [0, 0, 0, 4] {
        b.ue(v);
    }
    b.put(1, 1);
    b.put(1, 1);
    b.put(1, 8);
    b.put(0, 1);
    b.put(1, 1);
    b.put(5, 3);
    b.put(0, 1);
    b.put(1, 1);
    b.put(0x01_01_01, 24);
    b.put(0, 1);
    b.put(1, 1);
    b.put(1001, 32);
    b.put(60000, 32);
    b.put(1, 1);
    b.put(0, 4);
    b.finish()
}

/// Access unit `k`: an IDR random access point every 15 pictures, P pictures between.
fn avc_au(k: u64, profile: u8, level: u8) -> Vec<u8> {
    let key = k.is_multiple_of(15);
    let mut d = vec![0, 0, 0, 1, 0x09, if key { 0x10 } else { 0x30 }];
    if key {
        d.extend_from_slice(&[0, 0, 0, 1, 0x67]);
        d.extend(sps(profile, level));
        d.extend_from_slice(&[0, 0, 0, 1, 0x68, 0xCE, 0x3C, 0x80]);
        d.extend_from_slice(&[0, 0, 1, 0x06, 0x05, 0x10]);
        d.extend(std::iter::repeat_n(0x55, 16));
        d.push(0x80);
        d.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84]);
    } else {
        d.extend_from_slice(&[0, 0, 1, 0x41, 0x9A, 0x02]);
    }
    d.resize(if key { 40_000 } else { 8_000 }, 0x55);
    d
}

fn format(channels: usize) -> InputFormat {
    InputFormat {
        rate: InputRate::new(48_000).unwrap(),
        layout: InputLayout::default_for(channels).unwrap(),
    }
}

/// The source's channels at track frame `j`.
fn source_at(j: u64) -> usize {
    match j {
        0..60 => 6,
        60..120 => 2,
        120..180 => 1,
        _ => 6,
    }
}

/// A PMT section's version and the number_of_channels of each of its E-AC-3 descriptors, in
/// the order of its elementary streams.
fn pmt_fields(section: &[u8]) -> (u8, Vec<u8>) {
    let version = (section[5] >> 1) & 0x1F;
    let len = usize::from(u16::from_be_bytes([section[1], section[2]]) & 0x0FFF) + 3;
    let pil = usize::from(u16::from_be_bytes([section[10], section[11]]) & 0x0FFF);
    let mut i = 12 + pil;
    let mut out = Vec::new();
    while i + 5 <= len - 4 {
        let st = section[i];
        let eil = usize::from(u16::from_be_bytes([section[i + 3], section[i + 4]]) & 0x0FFF);
        let mut d = i + 5;
        while st == 0x87 && d + 2 <= i + 5 + eil {
            if section[d] == 0xCC {
                out.push(section[d + 3] & 7);
            }
            d += 2 + usize::from(section[d + 1]);
        }
        i += 5 + eil;
    }
    (version, out)
}

/// A/52 Table G.3 for an acmod.
fn channels_of(acmod: u8) -> u8 {
    match acmod {
        1 => 0,
        2 => 2,
        _ => 4,
    }
}

/// One audio frame on the carrier: its first and last packet, its PTS (90 kHz) and acmod.
#[derive(Clone, Copy, Debug)]
struct Frame {
    start: usize,
    end: usize,
    pts: u64,
    acmod: u8,
    /// Its last byte's arrival before its PTS, ms.
    margin: f64,
}

/// A program of synthetic H.264 and `tracks` auto E-AC-3 tracks at 448 kbit/s, all fed the
/// same live source (5.1, stereo, mono, 5.1), through the track, the table rebuild every
/// 250 ms and the carrier's mux, stepped by 1 ms of process time as the offline runtime does.
/// Every check that holds for any number of tracks is made here; it returns the program's
/// counters and, per track, the frames on the carrier.
fn run(tracks: usize) -> (tb_mux::ProgramStats, Vec<Vec<Frame>>) {
    let langs = ["eng", "spa", "fra"];
    let audio: Vec<String> = (0..tracks)
        .map(|i| {
            format!(
                "{{ language = \"{}\", codec = \"eac3\", layout = \"auto\", kbps = 448 }}",
                langs[i]
            )
        })
        .collect();
    let text = format!(
        "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n\
        [[carrier.program]]\nnumber = 1\nservice = \"s\"\n\
        video = {{ format = \"1080p\", codec = \"h264\", max_kbps = 6000 }}\n\
        audio = [ {} ]\n\
        [[service]]\nid = \"s\"\nname = \"S\"\nchannel = \"20.1\"\nsource_id = 1\n",
        audio.join(", ")
    );
    let plant = totalblonder::config::load(&text).unwrap();
    let c = &plant.carriers[0];
    let prog = &c.programs[0];
    let (profile, level) = match prog.psip.video.codec {
        tb_psip::lineup::VideoCodec::H264 {
            profile_idc,
            level_idc,
            ..
        } => (profile_idc, level_idc),
        tb_psip::lineup::VideoCodec::Mpeg2 => panic!("not H.264"),
    };
    let stc0 = 2_000_000_000u64;
    let delay = plant.output.delay_ms * (HZ / 1000);
    let p0 = delay + HZ / 10;
    let out_start = p0.saturating_sub(HZ / 2);
    let mux = tb_mux::Mux::new(mux_config(
        c,
        &plant.output,
        stc0,
        plant.leap,
        plant.dst,
        false,
    ))
    .unwrap();
    let (mut carrier, tx) = CarrierState::new(c.id, mux, stc0);
    let shared = CarrierTables::new(c, Versions::new());
    let mut targets = vec![TableTarget {
        lineup: c.lineup.clone(),
        tx: tx.clone(),
        tables: shared.clone(),
        services: vec![prog.service.clone()],
    }];
    let mut feeds = Vec::new();
    let mut track_list = Vec::new();
    for (k, plan) in prog.audio.iter().enumerate() {
        let (ltx, lrx) = std::sync::mpsc::sync_channel(totalblonder::audio::DRAIN_MAX);
        let follow = totalblonder::metrics::Gauge::default();
        follow.set(1);
        let switch = TrackSwitch::new(shared.clone(), &c.lineup, plan, 0, k);
        assert!(switch.is_some());
        let track = Track::new(
            c.id,
            plan,
            0,
            k,
            stc0,
            p0,
            tx.clone(),
            [Some(lrx), None],
            Some(follow),
            None,
        )
        .unwrap()
        .with_pmt_switch(switch);
        feeds.push(ltx);
        track_list.push(track);
    }
    let mut kernels = Kernels::new();

    let frames = 240u64;
    let end = p0 + frames * FRAME_TICKS;
    let mut bytes: Vec<u8> = Vec::new();
    let (mut j, mut k, mut made) = (0u64, 0u64, 0u64);
    let mut fed_channels = 0;
    let mut rng = 7u64;
    let mut noise = move || {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((rng >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * 0.4
    };
    let mut next_tables = 0u64;
    let feed = |feeds: &[SyncSender<LiveAudio>], m: &dyn Fn() -> LiveAudio| {
        for f in feeds {
            f.try_send(m()).unwrap();
        }
    };
    let step = HZ / 1000;
    let mut t = 0u64;
    let mut n0 = 0u64;
    while t < end + HZ / 10 {
        t += step;
        if t >= next_tables {
            rebuild(
                &mut targets,
                &plant.guide,
                &plant.ratings,
                plant.leap,
                UNIX0 + (t / HZ) as i64,
                None,
                None,
            );
            next_tables += HZ / 4;
        }
        // The tracks' frame j is made Δ before its time, the source's blocks half a second
        // ahead of it.
        while j < frames && p0 + j * FRAME_TICKS <= t + delay {
            let head = p0 + j * FRAME_TICKS;
            while p0 + made * HZ / 48_000 < head + HZ / 2 {
                let at = p0 + made * HZ / 48_000;
                let ch = source_at((at - p0) / FRAME_TICKS);
                if ch != fed_channels {
                    feed(&feeds, &|| LiveAudio::Format(format(ch)));
                    fed_channels = ch;
                }
                let planes: Vec<Vec<f32>> = (0..ch)
                    .map(|_| (0..1024).map(|_| noise()).collect())
                    .collect();
                feed(&feeds, &|| LiveAudio::Block {
                    at,
                    planes: planes.clone(),
                });
                made += 1024;
            }
            for tr in &mut track_list {
                tr.step(&mut kernels);
            }
            j += 1;
        }
        while p0 + k * VIDEO_FRAME <= (t + delay).min(end) {
            let dts = stc0 + p0 + k * VIDEO_FRAME;
            let au = VideoAu {
                data: avc_au(k, profile, level),
                pts: Stc(dts + VIDEO_FRAME),
                dts: Stc(dts),
                keyframe: k.is_multiple_of(15),
                reconfig: None,
            };
            tx.try_send(CarrierMsg::Video(0, au)).unwrap();
            k += 1;
        }
        if carrier.mux.stats().slots == 0 {
            let n = carrier.mux.clock().slot_at_or_after(Stc(stc0 + out_start));
            carrier.mux.start_at(n);
            n0 = n;
        }
        carrier.drain();
        carrier.wall(
            t,
            i128::from(UNIX0) * 1_000_000_000 + i128::from(t) * 1000 / 27,
        );
        carrier.produce_until(t, &mut |p| bytes.extend_from_slice(&p.0));
    }
    assert_eq!(carrier.refused.get(), 0);
    let s = carrier.mux.program_stats(0).unwrap();
    assert_eq!((s.audio_dropped, s.video_dropped), (0, 0), "{s:?}");
    // Per track: from the slate's stereo to 5.1, then stereo, mono and 5.1.
    assert_eq!(s.pmt_switches, 4 * tracks as u64, "{s:?}");
    eprintln!(
        "{tracks} track(s): {} audio frames, {} pictures; the longest a frame waited for its \
         PMT: {:.1} ms",
        s.audio_aus,
        s.video_aus,
        s.max_switch_wait as f64 / 27_000.0
    );

    // The carrier's packets: each PMT (packet, version, channels per track) and each track's
    // frames, and its elementary stream.
    let pmt_pid = prog.psip.pmt_pid.pid().get();
    let apids: Vec<u16> = prog.psip.audio.iter().map(|a| a.pid.pid().get()).collect();
    let mut pmts: Vec<(usize, u8, Vec<u8>)> = Vec::new();
    let mut seen: Vec<Vec<Frame>> = vec![Vec::new(); tracks];
    let mut es_bytes: Vec<Vec<u8>> = vec![Vec::new(); tracks];
    for (n, p) in bytes.as_chunks::<188>().0.iter().enumerate() {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        let pusi = p[1] & 0x40 != 0;
        let off = if p[3] & 0x20 != 0 {
            5 + usize::from(p[4])
        } else {
            4
        };
        if pid == pmt_pid && pusi {
            let (v, ch) = pmt_fields(&p[off + 1..]);
            assert_eq!(ch.len(), tracks);
            pmts.push((n, v, ch));
        } else if let Some(i) = apids.iter().position(|&a| a == pid) {
            if pusi {
                let pl = &p[off..];
                let b = &pl[9..14];
                let pts = (u64::from(b[0] >> 1 & 7) << 30)
                    | (u64::from(b[1]) << 22)
                    | (u64::from(b[2] >> 1) << 15)
                    | (u64::from(b[3]) << 7)
                    | u64::from(b[4] >> 1);
                let es = &pl[9 + usize::from(pl[8])..];
                assert_eq!(&es[..2], &[0x0B, 0x77]);
                seen[i].push(Frame {
                    start: n,
                    end: n,
                    pts,
                    acmod: (es[4] >> 1) & 7,
                    margin: 0.0,
                });
                es_bytes[i].extend_from_slice(es);
            }
            if let Some(f) = seen[i].last_mut() {
                f.end = n;
                let arrived = carrier.mux.clock().stc(n0 + n as u64 + 1).0;
                f.margin = (f.pts * 300) as f64 / 27_000.0 - arrived as f64 / 27_000.0;
            }
            if !pusi && !seen[i].is_empty() {
                es_bytes[i].extend_from_slice(&p[off..]);
            }
        }
    }
    let slot_s = 188.0 * 8.0 / plant.output.rate.bps() as f64;
    // The new PMT's own packet leaving TBsys (188 bytes at 1 Mbit/s) and Bsys (184 bytes at
    // 80 kbit/s), after the slot it was sent in.
    let valid_after = 188.0 * 8.0 / 1e6 + 184.0 * 8.0 / 80_000.0 + slot_s;
    for (i, fs) in seen.iter().enumerate() {
        let mut modes = Vec::new();
        for f in fs {
            // The PMT in force: the last one sent long enough before the frame to be valid.
            let in_force = pmts
                .iter()
                .rev()
                .find(|p| p.0 < f.start && (f.start - p.0) as f64 * slot_s >= valid_after)
                .unwrap();
            assert_eq!(
                in_force.2[i],
                channels_of(f.acmod),
                "track {i}, frame at {}",
                f.start
            );
            if modes.last() != Some(&f.acmod) {
                modes.push(f.acmod);
            }
        }
        // The source is 5.1 from the first frame (the PMT before it, the slate's stereo,
        // switches at it), then stereo, mono and 5.1.
        assert_eq!(modes, vec![7, 2, 1, 7], "track {i}");
        for w in fs.windows(2) {
            let (a, b) = (w[0], w[1]);
            if a.acmod != b.acmod {
                let (at, ..) = *pmts
                    .iter()
                    .find(|p| p.0 > a.end && p.2[i] == channels_of(b.acmod))
                    .unwrap();
                assert!(
                    pmts.iter()
                        .all(|p| p.0 < a.end || p.0 >= at || p.2[i] == channels_of(a.acmod))
                );
                eprintln!(
                    "track {i}: acmod {} -> {}: the PMT {:.2} ms after the last old packet, \
                     {:.2} ms before the first new one",
                    a.acmod,
                    b.acmod,
                    (at - a.end) as f64 * slot_s * 1000.0,
                    (b.start - at) as f64 * slot_s * 1000.0
                );
            }
        }
    }
    let mut versions: Vec<u8> = pmts.iter().map(|p| p.1).collect();
    versions.dedup();
    // Version 0 (the slate's stereo) is replaced by the first switch before it is sent; then
    // one version per switch.
    let want: Vec<u8> = (1..=4 * tracks as u8).collect();
    assert_eq!(versions, want);

    let r = tb_ts_verify::check(
        &bytes,
        &tb_ts_verify::Options {
            rate: Some(plant.output.rate.bps() as f64),
            tsid: Some(c.lineup.tsid()),
            ..tb_ts_verify::Options::default()
        },
    );
    let serious: Vec<&str> = r
        .counts
        .keys()
        .filter(|k| k.info().severity <= tb_ts_verify::Severity::S3)
        .map(|k| k.info().id)
        .collect();
    assert!(serious.is_empty(), "{serious:?}\n{}", r.details());
    eprintln!(
        "tb-ts-verify: {:?}",
        r.counts.keys().map(|k| k.info().id).collect::<Vec<_>>()
    );

    if std::process::Command::new("ffprobe")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("ffmpeg not found: decode skipped");
        return (s, seen);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("carrier.ts");
    std::fs::write(&path, &bytes).unwrap();
    for (i, fs) in seen.iter().enumerate() {
        // The track decoded strictly, every frame: its elementary stream as E-AC-3, and the
        // carrier with the track mapped (the synthetic video's slices are not decodable:
        // what ffmpeg says about them while probing is left out).
        let es_path = dir.path().join(format!("track{i}.eac3"));
        std::fs::write(&es_path, &es_bytes[i]).unwrap();
        let out = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-err_detect"])
            .arg("crccheck+bitstream+buffer+explode")
            .args(["-xerror", "-f", "eac3", "-i"])
            .arg(&es_path)
            .args(["-ac", "2", "-f", "s16le", "-"])
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success() && err.is_empty(), "{err}");
        assert_eq!(out.stdout.len(), fs.len() * 1536 * 4);
        let map = format!("0:a:{i}");
        let out = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-err_detect"])
            .arg("crccheck+bitstream+buffer+explode")
            .args(["-xerror", "-i"])
            .arg(&path)
            .args(["-map", &map, "-ac", "2", "-f", "s16le", "-"])
            .output()
            .unwrap();
        let err: Vec<String> = String::from_utf8_lossy(&out.stderr)
            .lines()
            .filter(|l| !l.starts_with("[h264 @"))
            .map(str::to_owned)
            .collect();
        assert!(out.status.success() && err.is_empty(), "{err:?}");
        assert_eq!(out.stdout.len(), fs.len() * 1536 * 4);
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "quiet", "-select_streams", &format!("a:{i}")])
            .args(["-show_entries", "frame=channels", "-of", "csv=p=0"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(out.status.success());
        let counts: Vec<u32> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|l| l.trim().trim_end_matches(',').parse().ok())
            .collect();
        let want: Vec<u32> = fs
            .iter()
            .map(|f| match f.acmod {
                1 => 1,
                2 => 2,
                _ => 6,
            })
            .collect();
        assert_eq!(
            counts, want,
            "ffprobe's channels of track {i}, frame by frame"
        );
        let mut runs = counts.clone();
        runs.dedup();
        eprintln!(
            "track {i}: ffmpeg decoded {} frames strictly; ffprobe's channels by run: {runs:?}",
            counts.len()
        );
    }
    (s, seen)
}

#[test]
fn an_auto_eac3_track_switches_with_its_pmt() {
    run(1);
}

/// Two auto E-AC-3 tracks of one program fed the same source switch on the same frame: two
/// switches, consecutive versions (the second also says the first track's new mode). The
/// second track's switch is sent once the first's has gone whole, so its frame waits for two
/// PMTs in Bsys at most; it still goes inside its lead: no frame is late, and each frame of a
/// new mode ends before its PTS.
#[test]
fn two_tracks_switching_on_one_frame_take_consecutive_versions() {
    let (s, seen) = run(2);
    // The two tracks' frames carry the same PTS, and change mode on the same ones.
    assert_eq!(seen[0].len(), seen[1].len());
    for (a, b) in seen[0].iter().zip(&seen[1]) {
        assert_eq!((a.pts, a.acmod), (b.pts, b.acmod));
    }
    for (i, fs) in seen.iter().enumerate() {
        let least = fs
            .windows(2)
            .filter(|w| w[0].acmod != w[1].acmod)
            .map(|w| w[1].margin)
            .fold(f64::MAX, f64::min);
        let usual = fs.iter().map(|f| f.margin).fold(f64::MAX, f64::min);
        eprintln!(
            "track {i}: the first frames of new modes end at least {least:.1} ms before their \
             PTS (any frame: {usual:.1} ms)"
        );
        assert!(least > 0.0);
    }
    eprintln!(
        "two tracks: the longest a frame waited for its PMT {:.1} ms",
        s.max_switch_wait as f64 / 27_000.0
    );
}
