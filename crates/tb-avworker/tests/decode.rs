//! The real worker, sandboxed, decodes H.264 and AAC: counts, sizes, timestamps, and the
//! pixels against the `ffmpeg` program's own decode of the same stream.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::time::Duration;

use common::*;
use tb_decoder_client::{Decoded, Event};
use tb_media::{PixelFormat, Range};

#[test]
fn h264_and_aac_match_ffmpeg() {
    if !have_ffmpeg() {
        return;
    }
    let d = dir("h264-aac");
    let frames = 60;
    let evs = av_session(&d, "320x240", frames);
    let want_v = reference(
        &h264(&d, "320x240", frames, &[]),
        &["-f", "rawvideo", "-pix_fmt", "yuv420p"],
    );
    let frame_bytes = 320 * 240 * 3 / 2;
    assert_eq!(want_v.len(), frame_bytes * frames as usize);
    let r = reference(&aac(&d, 2), &["-f", "f32le", "-c:a", "pcm_f32le"]);
    let want_a: Vec<f32> = r
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| f32::from_le_bytes(*b))
        .collect();

    let mut dec = spawn(config());
    eprintln!("confinement: {}", dec.confinement().unwrap());
    let mut video = 0usize;
    let mut audio: Vec<Vec<f32>> = vec![Vec::new(), Vec::new()];
    let mut last_audio_pts = None;
    let mut on_frame = |f: Decoded| match f {
        Decoded::Video(v) => {
            assert_eq!((v.desc.width, v.desc.height), (320, 240));
            assert_eq!(v.desc.format, PixelFormat::Yuv420p);
            assert_eq!(v.desc.pts, Some(video as i64 * 3000), "picture {video}");
            assert!(!v.desc.corrupt);
            assert_ne!(v.desc.range, Range::Full);
            let got = packed_yuv(&v);
            let want = &want_v[video * frame_bytes..(video + 1) * frame_bytes];
            assert!(got == want, "picture {video} differs from ffmpeg's");
            video += 1;
        }
        Decoded::DeviceVideo(_) => panic!("a device frame from a software decoder"),
        Decoded::Audio(a) => {
            assert_eq!((a.desc.sample_rate, a.desc.channels), (48_000, 2));
            if let (Some(p), Some(q)) = (last_audio_pts, a.desc.pts) {
                assert!(q > p, "audio timestamps go forward");
            }
            last_audio_pts = a.desc.pts;
            for (c, buf) in audio.iter_mut().enumerate() {
                buf.extend(a.channel(c).unwrap());
            }
        }
    };
    send_all(&mut dec, evs, &mut on_frame);
    drain(&mut dec, &mut on_frame, Duration::from_secs(30));
    assert_eq!(video, frames as usize);
    // the same samples as ffmpeg's decoder (float AAC: equal to within rounding)
    assert_eq!(audio[0].len() * 2, want_a.len(), "audio sample count");
    let mut max_err = 0f32;
    for (i, pair) in want_a.as_chunks::<2>().0.iter().enumerate() {
        max_err = max_err
            .max((pair[0] - audio[0][i]).abs())
            .max((pair[1] - audio[1][i]).abs());
    }
    eprintln!(
        "audio: {} samples, max difference {max_err}",
        audio[0].len()
    );
    assert!(max_err < 1e-4, "audio differs from ffmpeg's by {max_err}");
    let s = dec.stats();
    eprintln!("stats: {s:?}");
    assert_eq!(s.violations, 0);
    assert_eq!(s.dropped_full, 0);
    assert_eq!(s.worker.dropped_no_slot, 0);
    dec.shutdown(Duration::from_secs(2));
}

/// H.222.0 §2.7.4 asks for a PTS at most 0.7 s apart, not on every picture, and §2.7.5 lets
/// a PES go without one: a DVD remuxed to MPEG-TS has a PTS on one picture in five. Each of
/// the others still has its presentation time (§2.4.3.7, `tp_n(k)`): the time of the picture
/// before it in display order plus that picture's display period (H.262 §6.3.10's frame
/// rate, `repeat_first_field`). The worker gives each picture that time.
///
/// Until 2026-12-09 such a picture came out with no time (libav's best effort has none to
/// give without a PTS or DTS), and the server drops a picture without a time (`live.rs`):
/// a PAL DVD clip aired at five pictures a second, each shown for six ticks.
#[test]
#[ignore = "fails: pictures whose PES has no PTS come out with no time (H.222.0 §2.4.3.7, §2.7.4)"]
fn pictures_without_a_pts_are_timed_after_the_one_before() {
    if !have_ffmpeg() {
        return;
    }
    let d = dir("sparse-pts");
    // MPEG-2 at 25 Hz with B pictures (90 kHz: 3600 a picture); H.264 at 30 Hz (3000)
    let m2v = split_m2v(&std::fs::read(mpeg2(&d, "176x144", 48)).unwrap());
    let avc = split_aud(&std::fs::read(h264(&d, "176x144", 48, &[])).unwrap());
    let cases = [
        (tb_media::CodecId::Mpeg2Video, 3600, m2v),
        (
            tb_media::CodecId::H264,
            3000,
            avc.into_iter()
                .enumerate()
                .map(|(k, u)| (k as u64, u))
                .collect(),
        ),
    ];
    for (codec, period, units) in cases {
        let n = units.len();
        assert_eq!(n, 48, "{codec:?}: access units");
        let mut evs = vec![tb_media::InputEvent::Streams(vec![video_stream(0, codec)])];
        // a PTS on the first picture and on every fifth after it (as the DVD has), no DTS
        // and no duration (as `tb_tsin` gives a PES without them)
        for (k, (place, data)) in units.into_iter().enumerate() {
            let timed = k % 5 == 0;
            let pts = timed.then_some(place as i64 * period);
            evs.push(tb_media::InputEvent::Packet(tb_media::Packet {
                stream: tb_media::StreamIndex(0),
                pts,
                dts: None,
                duration: None,
                keyframe: k == 0,
                data,
            }));
        }
        evs.push(end());
        let mut dec = spawn(config());
        let mut times = Vec::new();
        let mut on_frame = |f: Decoded| {
            if let Decoded::Video(v) = f {
                times.push(v.desc.pts);
            }
        };
        send_all(&mut dec, evs, &mut on_frame);
        drain(&mut dec, &mut on_frame, Duration::from_secs(30));
        dec.shutdown(Duration::from_secs(2));
        // every picture, in display order, each one period after the one before
        let want: Vec<Option<i64>> = (0..n as i64).map(|k| Some(k * period)).collect();
        assert_eq!(times, want, "{codec:?}: the pictures' times");
    }
}

#[test]
fn frames_outlive_their_worker_and_slots_come_back() {
    if !have_ffmpeg() {
        return;
    }
    let d = dir("slots");
    let mut c = config();
    // fewer slots than pictures: the session completes only if slots are given back
    c.video_slots = 2;
    let mut dec = spawn(c);
    let mut evs = av_session(&d, "320x240", 60);
    evs.retain(|e| !matches!(e, tb_media::InputEvent::Packet(p) if p.stream.0 == 1));
    let mut kept = None;
    let mut seen = 0;
    let mut on_frame = |f: Decoded| {
        seen += 1;
        if kept.is_none() {
            kept = Some(f);
        }
    };
    send_all(&mut dec, evs, &mut on_frame);
    drain(&mut dec, &mut on_frame, Duration::from_secs(60));
    assert_eq!(seen, 60);
    // the worker goes; the frame held stays readable, with the same pixels
    let Some(Decoded::Video(v)) = kept else {
        panic!()
    };
    let before = packed_yuv(&v);
    dec.shutdown(Duration::from_secs(2));
    assert_eq!(packed_yuv(&v), before);
    assert_eq!(before.len(), 320 * 240 * 3 / 2);
}

#[test]
fn refused_codecs_are_reported() {
    let mut dec = spawn(config());
    dec.try_send(tb_media::InputEvent::Streams(vec![video_stream(
        3,
        tb_media::CodecId::Text,
    )]))
    .unwrap();
    let evs = wait_event(&mut dec, Duration::from_secs(5), |e| {
        matches!(e, Event::StreamRefused { .. })
    });
    assert!(evs.iter().any(|e| matches!(
        e,
        Event::StreamRefused {
            stream,
            reason: tb_decoder_client::proto::wire::Refusal::NotAllowed
        } if stream.0 == 3
    )));
}

/// Two decoders in one worker ([`tb_decoder_client::PoolConfig::shared`]): each decodes its
/// own stream whole, as in a worker of its own; one that is shut down leaves the other
/// decoding; and the worker is one process.
#[test]
fn two_decoders_share_a_worker() {
    if !have_ffmpeg() {
        return;
    }
    let d = dir("shared");
    let mut c = config();
    c.shared = 2;
    let pool = tb_decoder_client::DecoderPool::new(c).unwrap();
    let mut a = pool.spawn("a").unwrap();
    let mut b = pool.spawn("b").unwrap();
    assert!(
        a.wait_ready(Duration::from_secs(10)),
        "a's session not ready"
    );
    assert!(
        b.wait_ready(Duration::from_secs(10)),
        "b's session not ready"
    );
    let only_video = |mut evs: Vec<tb_media::InputEvent>| {
        evs.retain(|e| !matches!(e, tb_media::InputEvent::Packet(p) if p.stream.0 == 1));
        evs
    };
    let evs_a = only_video(av_session(&d, "320x240", 40));
    let evs_b = only_video(av_session(&d, "160x120", 50));
    let (mut na, mut nb) = (0, 0);
    let mut on_a = |f: Decoded| {
        if let Decoded::Video(v) = f {
            assert_eq!((v.desc.width, v.desc.height), (320, 240));
            na += 1;
        }
    };
    let mut on_b = |f: Decoded| {
        if let Decoded::Video(v) = f {
            assert_eq!((v.desc.width, v.desc.height), (160, 120));
            nb += 1;
        }
    };
    send_all(&mut a, evs_a, &mut on_a);
    drain(&mut a, &mut on_a, Duration::from_secs(30));
    // one worker for both: the same process
    let pid = |d: &tb_decoder_client::Decoder| d.worker_pid();
    send_all(&mut b, evs_b.clone(), &mut on_b);
    assert!(
        pid(&a).is_some() && pid(&a) == pid(&b),
        "{:?} {:?}",
        pid(&a),
        pid(&b)
    );
    // the first goes; the second decodes on
    a.shutdown(Duration::from_secs(2));
    drain(&mut b, &mut on_b, Duration::from_secs(30));
    assert_eq!((na, nb), (40, 50));
    let s = b.stats();
    assert_eq!(s.violations, 0, "{s:?}");
    b.shutdown(Duration::from_secs(2));
}
