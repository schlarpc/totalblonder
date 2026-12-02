//! Key frames sent alone (`PacketRef::alone`: an input at key frames only, or one whose
//! decoder is behind): each gives its picture at once, with its own time.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use std::time::{Duration, Instant};

use common::*;
use tb_decoder_client::Decoded;
use tb_media::{CodecId, InputEvent};

/// Ten key frames of an H.264 stream with B pictures, a second apart, each sent alone: every
/// one gives one picture, with the key frame's time, before the next is sent. Then the
/// stream goes on whole from a key frame, and every picture of it comes.
///
/// (The worker flushed the parser for each and fed the same parser again: the second key
/// frame gave no picture, the third one a picture without a time, and from there every other
/// key frame a picture with the time of a key frame one or two before it. The server took
/// those pictures for late ones, so an input at key frames only was never ahead again.)
#[test]
fn every_key_frame_sent_alone_gives_its_picture_at_once() {
    if !have_ffmpeg() {
        return;
    }
    let d = dir("alone");
    let frames = 330usize;
    let aus = split_aud(&std::fs::read(h264(&d, "704x480", frames as u32, &["-bf", "2"])).unwrap());
    assert_eq!(aus.len(), frames);
    let pkt = |k: usize| match packet(
        0,
        k as i64 * 3000,
        3000,
        k.is_multiple_of(30),
        aus[k].clone(),
    ) {
        InputEvent::Packet(p) => p,
        _ => unreachable!(),
    };
    let mut dec = spawn(config());
    dec.try_send(InputEvent::Streams(vec![video_stream(0, CodecId::H264)]))
        .unwrap();
    for k in (0..300).step_by(30) {
        dec.try_send_alone(pkt(k)).unwrap();
        // (the next key frame is not sent until this one's picture has come: nothing
        // pushes it out but the worker itself)
        let end = Instant::now() + Duration::from_secs(10);
        let pts = loop {
            match dec.poll(Some(Instant::now() + Duration::from_millis(20))) {
                Some(Decoded::Video(f)) => break f.desc.pts,
                Some(_) => panic!("not a picture"),
                None => assert!(Instant::now() < end, "no picture of key frame {k}"),
            }
        };
        assert_eq!(pts, Some(k as i64 * 3000), "the picture of key frame {k}");
        assert!(
            dec.poll(Some(Instant::now() + Duration::from_millis(50)))
                .is_none(),
            "one picture for key frame {k}"
        );
    }
    // back to every picture, from the next key frame
    let mut n = 0;
    let mut count = |f: Decoded| n += usize::from(matches!(f, Decoded::Video(_)));
    let mut evs: Vec<InputEvent> = (300..frames).map(|k| InputEvent::Packet(pkt(k))).collect();
    evs.push(end());
    send_all(&mut dec, evs, &mut count);
    drain(&mut dec, &mut count, Duration::from_secs(30));
    assert_eq!(n, frames - 300);
    let s = dec.stats();
    assert_eq!((s.violations, s.worker.decode_errors), (0, 0), "{s:?}");
    dec.shutdown(Duration::from_secs(2));
}
