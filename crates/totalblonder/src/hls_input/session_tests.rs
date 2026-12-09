//! Fetch loops and sessions against hostile origins, on listeners of this host.

use std::io::Write;
use std::net::TcpStream;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

use super::http::tests::{ok, serve};
use super::*;

/// The path of a request (`GET /a/b?c HTTP/1.1` gives `/a/b`).
fn path(request: &str) -> &str {
    let target = request.split(' ').nth(1).unwrap_or("");
    target.split('?').next().unwrap_or("")
}

fn not_found(s: &mut TcpStream) {
    let _ =
        s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
}

/// An origin that answers by path with `answer`, and how often each path was asked for.
fn origin(
    answer: impl Fn(&str, &mut TcpStream) + Send + Sync + 'static,
) -> (Url, Arc<Mutex<HashMap<String, usize>>>) {
    let asked: Arc<Mutex<HashMap<String, usize>>> = Arc::default();
    let seen = asked.clone();
    let (url, _) = serve(move |rq, s| {
        let p = path(rq).to_owned();
        *seen.lock().unwrap().entry(p.clone()).or_default() += 1;
        answer(&p, s);
    });
    (url.join("live.m3u8").unwrap(), asked)
}

/// Runs the fetch loop of the playlist at `url` for `d`; what it sent the merger.
fn fetch_for(url: &Url, d: Duration) -> Vec<FromFetch> {
    let (mut tx, mut rx) = lanes(1, LANE_BUDGET);
    let stop = Arc::new(AtomicBool::new(false));
    let slot = Slot::all().next().unwrap();
    let c = Http::new(url).unwrap();
    let f = Fetcher::new(
        slot,
        (url.clone(), None),
        c,
        tx.pop().unwrap(),
        stop.clone(),
        InputStats::default(),
    );
    let t = std::thread::spawn(move || f.run());
    std::thread::sleep(d);
    stop.store(true, Ordering::Relaxed);
    t.join().unwrap();
    std::iter::from_fn(|| rx.pop(0)).collect()
}

fn count(asked: &Mutex<HashMap<String, usize>>, path: &str) -> usize {
    asked.lock().unwrap().get(path).copied().unwrap_or(0)
}

/// The audit's hot loop: a segment that cannot be fetched was asked for again at once,
/// forever. It is asked for three times with rests between, then passed over.
#[test]
fn a_failing_segment_is_not_hammered() {
    let (url, asked) = origin(|p, s| match p {
        "/live.m3u8" => ok(
            s,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\ns0.ts\n#EXTINF:1,\ns1.ts\n",
        ),
        _ => not_found(s),
    });
    let sent = fetch_for(&url, Duration::from_millis(2500));
    // s0 at 0 s, then after a rest of 0.25 s and the playlist again (half a target
    // duration later) at about 0.8 s, then after 0.5 s and the playlist at about 1.8 s;
    // s1 only after a rest of a second more
    assert_eq!(count(&asked, "/s0.ts"), 3);
    assert_eq!(count(&asked, "/s1.ts"), 0);
    assert!(
        count(&asked, "/live.m3u8") <= 4,
        "{:?}",
        asked.lock().unwrap()
    );
    assert!(sent.is_empty(), "no reason to end the session yet");
}

/// A playlist that never parses, with no playlist loaded: each failure is followed by a
/// longer rest (0.25 s, 0.5 s, 1 s, …).
#[test]
fn a_bad_playlist_is_not_hammered() {
    for body in [
        &b"hello"[..],
        b"#EXTM3U\n#EXT-X-TARGETDURATION:NaN\n#EXTINF:2,\ns0.ts\n",
    ] {
        let (url, asked) = origin(move |_, s| ok(s, body));
        let _ = fetch_for(&url, Duration::from_millis(1600));
        // at 0 s, 0.25 s and 0.75 s; the fourth is due at 1.75 s
        assert_eq!(count(&asked, "/live.m3u8"), 3);
    }
    // an origin that refuses the playlist outright, likewise
    let (url, asked) = origin(|_, s| not_found(s));
    let _ = fetch_for(&url, Duration::from_millis(1600));
    assert_eq!(count(&asked, "/live.m3u8"), 3);
}

/// An origin whose playlist names a new segment every time it is read, each of them empty:
/// nothing fails, and still the loop rests between turns (it asked as fast as the origin
/// answered).
#[test]
fn a_fast_origin_does_not_make_the_loop_spin() {
    let n = Arc::new(AtomicUsize::new(0));
    let (url, asked) = origin(move |p, s| match p {
        "/live.m3u8" => {
            let k = n.fetch_add(1, Ordering::SeqCst);
            let text = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXT-X-MEDIA-SEQUENCE:{k}\n#EXTINF:0.001,\ns.ts\n"
            );
            ok(s, text.as_bytes());
        }
        _ => ok(s, b""),
    });
    let _ = fetch_for(&url, Duration::from_millis(1000));
    // a playlist at most every 50 ms, a segment between
    let (lists, segments) = (count(&asked, "/live.m3u8"), count(&asked, "/s.ts"));
    assert!(
        lists <= 22 && segments <= 22,
        "{lists} playlists, {segments} segments"
    );
    assert!(lists >= 2, "and it does go on: {lists}");
}

/// An init segment that keeps failing cannot be passed over: the session ends.
#[test]
fn an_init_segment_that_keeps_failing_ends_the_session() {
    let (url, asked) = origin(|p, s| match p {
        "/live.m3u8" => ok(
            s,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\ns0.mp4\n",
        ),
        _ => not_found(s),
    });
    let sent = fetch_for(&url, Duration::from_millis(2400));
    assert_eq!(count(&asked, "/init.mp4"), 3);
    assert_eq!(count(&asked, "/s0.mp4"), 0);
    assert!(
        matches!(&sent[..], [FromFetch::Stop(why)] if why.contains("failed too often")),
        "one reason to stop"
    );
}

fn bx(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut v = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(payload);
    v
}

/// An init segment: track 1, AC-3 audio, `timescale` ticks a second.
fn init(timescale: u32) -> Vec<u8> {
    let tkhd = [&[0u8; 12][..], &1u32.to_be_bytes()].concat();
    let mdhd = [&[0u8; 12][..], &timescale.to_be_bytes(), &[0; 8]].concat();
    let hdlr = [&[0u8; 8][..], b"soun"].concat();
    let stsd = [&[0u8; 8][..], &bx(b"ac-3", &[0u8; 28])].concat();
    let mdia = [
        bx(b"mdhd", &mdhd),
        bx(b"hdlr", &hdlr),
        bx(b"minf", &bx(b"stbl", &bx(b"stsd", &stsd))),
    ]
    .concat();
    bx(
        b"moov",
        &bx(b"trak", &[bx(b"tkhd", &tkhd), bx(b"mdia", &mdia)].concat()),
    )
}

/// A fragment of track 1: `n` samples of `size` bytes and `dur` ticks each, from decode
/// time `base`.
fn fragment(base: u64, n: u32, size: u32, dur: u32) -> Vec<u8> {
    let moof = |offset: u32| {
        let tfhd = [
            &[0, 0x02, 0, 0x18][..],
            &1u32.to_be_bytes(),
            &dur.to_be_bytes(),
            &size.to_be_bytes(),
        ]
        .concat();
        let tfdt = [&[1, 0, 0, 0][..], &base.to_be_bytes()].concat();
        let trun = [&[0, 0, 0, 1][..], &n.to_be_bytes(), &offset.to_be_bytes()].concat();
        let traf = [bx(b"tfhd", &tfhd), bx(b"tfdt", &tfdt), bx(b"trun", &trun)].concat();
        bx(b"moof", &bx(b"traf", &traf))
    };
    let offset = moof(0).len() as u32 + 8;
    [moof(offset), bx(b"mdat", &vec![0u8; (n * size) as usize])].concat()
}

/// A sink that keeps what it is given.
struct Keep(Arc<Mutex<Vec<InputEvent>>>);

impl EventSink for Keep {
    fn event(&mut self, ev: InputEvent) {
        self.0.lock().unwrap().push(ev);
    }
}

/// A clock that says the server is stopping from a given time on.
struct Until(Instant);

impl Clock for Until {
    fn now(&self) -> u64 {
        0
    }
    fn sleep_until(&self, _: u64) -> bool {
        !self.stopping()
    }
    fn unix_nanos_at(&self, _: u64) -> i128 {
        0
    }
    fn stopping(&self) -> bool {
        Instant::now() >= self.0
    }
}

/// Runs a session of the media playlist at `url` for at most `d`: whether it ended by
/// itself, how long it took, and what the sink was given.
fn session_for(url: &Url, d: Duration) -> (bool, Duration, Vec<InputEvent>) {
    let events: Arc<Mutex<Vec<InputEvent>>> = Arc::default();
    let mut sink = Keep(events.clone());
    let c = Http::new(url).unwrap();
    let t = Instant::now();
    let clock = Until(t + d);
    let ended = session(
        &c,
        None,
        vec![(url.clone(), None)],
        &mut sink,
        &InputStats::default(),
        &clock,
    );
    let took = t.elapsed();
    let got = std::mem::take(&mut *events.lock().unwrap());
    (ended, took, got)
}

fn packets(events: &[InputEvent]) -> Vec<&Packet> {
    events
        .iter()
        .filter_map(|e| match e {
            InputEvent::Packet(p) => Some(p),
            _ => None,
        })
        .collect()
}

/// The audit's growth: a playlist that lists far more than real time (two thousand
/// segments of a megabyte and a second each, and `HOLD-BACK=1e12` to start at the oldest)
/// was fetched as fast as the origin served it, into a channel and a heap with no bound.
/// Now the fetching follows the playout: a lane's worth and a window ahead of it.
#[test]
fn a_playlist_far_ahead_of_real_time_is_fetched_at_the_pace_of_playout() {
    let mut list = String::from(
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-SERVER-CONTROL:HOLD-BACK=1e12\n#EXT-X-MAP:URI=\"init.mp4\"\n",
    );
    for k in 0..2000 {
        list += &format!("#EXTINF:1,\ns{k}.mp4\n");
    }
    let (url, asked) = origin(move |p, s| match p {
        "/live.m3u8" => ok(s, list.as_bytes()),
        "/init.mp4" => ok(s, &init(1000)),
        p => {
            let k: u64 = p
                .trim_start_matches("/s")
                .trim_end_matches(".mp4")
                .parse()
                .unwrap();
            // ten samples of 100 kB, a tenth of a second each
            ok(s, &fragment(k * 1000, 10, 100_000, 100));
        }
    });
    let (ended, _, events) = session_for(&url, Duration::from_millis(2500));
    assert!(!ended, "the clock stopped it");
    let fetched: usize = asked
        .lock()
        .unwrap()
        .iter()
        .filter(|(p, _)| p.starts_with("/s"))
        .map(|(_, n)| *n)
        .sum();
    // 2.5 s played and 2 s of window: 5 segments; 8 MiB of lane: 8 more; one in hand
    assert!((4..=20).contains(&fetched), "{fetched} segments fetched");
    // and what went out is what was due: about 2.3 s of packets, in order
    assert!(matches!(events.first(), Some(InputEvent::Streams(_))));
    assert!(matches!(events.last(), Some(InputEvent::End(_))));
    let out = packets(&events);
    assert!((10..=30).contains(&out.len()), "{} packets out", out.len());
    assert!(out.windows(2).all(|w| w[0].dts < w[1].dts));
    assert_eq!(out[0].dts, Some(0), "from the oldest segment");
}

/// The audit's panic: after a segment at decode time zero, one with a `tfdt` of
/// 0x7FFFFFFFFFFFFFFF. `Instant + Duration::from_secs_f64(t - t_0)` panicked in the merger.
/// The session ends, with what was good before the jump delivered or dropped, not held.
#[test]
fn a_jump_in_the_time_stamps_ends_the_session() {
    for jump in [i64::MAX as u64, 1 << 40, 61_500] {
        let (url, _) = origin(move |p, s| {
            match p {
            "/live.m3u8" => ok(
                s,
                b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-SERVER-CONTROL:HOLD-BACK=100\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\ns0.mp4\n#EXTINF:1,\ns1.mp4\n#EXTINF:1,\ns2.mp4\n",
            ),
            "/init.mp4" => ok(s, &init(1000)),
            "/s0.mp4" => ok(s, &fragment(0, 10, 100, 100)),
            "/s1.mp4" => ok(s, &fragment(jump, 1, 100, 0)),
            _ => ok(s, &fragment(2000, 10, 100, 100)),
        }
        });
        let (ended, took, events) = session_for(&url, Duration::from_secs(20));
        assert!(ended, "the session ended by itself ({jump})");
        assert!(took < Duration::from_secs(5), "and at once: {took:?}");
        assert!(matches!(events.last(), Some(InputEvent::End(_))));
        assert!(packets(&events).iter().all(|p| p.dts < Some(1000)));
    }
}

/// The merger by itself, fed by hand: it takes from a lane only what is due within the
/// window, so the rest stays in the lane (where it holds up the fetch thread); and a
/// scheduled packet with an air time far in the future ends the session.
#[test]
fn the_merger_takes_what_is_due_soon_and_refuses_what_is_far() {
    let slot = Slot::all().next().unwrap();
    let info = StreamInfo {
        index: slot.stream(Local::new(1).unwrap()),
        codec: tb_media::CodecId::Ac3,
        time_base: Rational::new(1, 1000).unwrap(),
        extradata: Vec::new(),
        video: VideoHint {
            width: None,
            height: None,
            frame_rate: None,
        },
        audio: AudioHint {
            sample_rate: None,
            channels: None,
        },
        language: None,
    };
    let packet = |dts: i64| Packet {
        stream: info.index,
        pts: Some(dts),
        dts: Some(dts),
        duration: None,
        keyframe: true,
        data: vec![0u8; 100],
    };
    let stop = AtomicBool::new(false);
    let run = |rx: &mut LanesRx<FromFetch>, d: Duration| {
        let events: Arc<Mutex<Vec<InputEvent>>> = Arc::default();
        let mut sink = Keep(events.clone());
        let clock = Until(Instant::now() + d);
        let why = merge(rx, 1, None, &mut sink, &InputStats::default(), &clock);
        let got = std::mem::take(&mut *events.lock().unwrap());
        (why, got)
    };
    // fifty packets a second apart, all there at once
    let (tx, mut rx) = lanes::<FromFetch>(1, LANE_BUDGET);
    assert!(tx[0].push(FromFetch::Streams(slot, vec![info.clone()]), &stop));
    for k in 0..50 {
        assert!(tx[0].push(FromFetch::Packet(packet(k * 1000), k as f64, None), &stop));
    }
    let (why, events) = run(&mut rx, Duration::from_millis(1300));
    assert_eq!(why, None);
    // due at 0.5 s, 1.5 s, 2.5 s, …: by 1.3 s two are out and those due within 3.3 s taken
    assert_eq!(packets(&events).len(), 2);
    let left = rx.waiting(0) / 228;
    assert!((45..=47).contains(&left), "{left} packets left in the lane");
    // a live packet beyond the horizon
    let (tx, mut rx) = lanes::<FromFetch>(1, LANE_BUDGET);
    assert!(tx[0].push(FromFetch::Packet(packet(0), 0.0, None), &stop));
    assert!(tx[0].push(FromFetch::Packet(packet(1), i64::MAX as f64, None), &stop));
    let (why, _) = run(&mut rx, Duration::from_secs(10));
    assert!(why.is_some_and(|w| w.contains("time stamps jumped")));
    // a scheduled packet that airs in thirty thousand years
    let (tx, mut rx) = lanes::<FromFetch>(1, LANE_BUDGET);
    let air = unix_now() + 1e12;
    assert!(tx[0].push(FromFetch::Packet(packet(0), air, Some(air)), &stop));
    let (why, _) = run(&mut rx, Duration::from_secs(10));
    assert!(why.is_some_and(|w| w.contains("time stamps jumped")));
    // every sender gone: the session is over
    let (tx, mut rx) = lanes::<FromFetch>(1, LANE_BUDGET);
    drop(tx);
    let (why, _) = run(&mut rx, Duration::from_secs(10));
    assert_eq!(why.as_deref(), Some("every playlist stopped"));
}

/// Runs the fetch loop of the playlist at `url` at `speed` (film mode) for `d`.
fn fetch_at(url: &Url, d: Duration, speed: crate::speed::Speed) -> Vec<FromFetch> {
    let (mut tx, mut rx) = lanes(1, LANE_BUDGET);
    let stop = Arc::new(AtomicBool::new(false));
    let slot = Slot::all().next().unwrap();
    let c = Http::new(url).unwrap();
    let f = Fetcher::new(
        slot,
        (url.clone(), None),
        c,
        tx.pop().unwrap(),
        stop.clone(),
        InputStats::default(),
    )
    .with_speed(Some(speed));
    let t = std::thread::spawn(move || f.run());
    std::thread::sleep(d);
    stop.store(true, Ordering::Relaxed);
    t.join().unwrap();
    std::iter::from_fn(|| rx.pop(0)).collect()
}

/// Unix seconds as an `EXT-X-PROGRAM-DATE-TIME` (UTC, whole seconds).
fn date(unix: i64) -> String {
    let (days, secs) = (unix.div_euclid(86_400), unix.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

/// Film mode on a live playlist: refused, the session ends saying why (GUIDE §5 "Frame
/// rates": a live input plays at its producer's pace).
#[test]
fn a_live_playlist_at_a_speed_is_refused() {
    let (url, asked) = origin(|p, s| match p {
        "/live.m3u8" => ok(
            s,
            b"#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\ns0.ts\n#EXTINF:1,\ns1.ts\n",
        ),
        _ => ok(s, b""),
    });
    let sent = fetch_at(&url, Duration::from_millis(800), crate::speed::Speed::FILM);
    assert!(
        matches!(&sent[..], [FromFetch::Stop(why)] if why.contains("needs a VOD playlist")),
        "refused"
    );
    assert_eq!(count(&asked, "/s0.ts"), 0, "nothing of it played");
}

/// Film mode on a scheduled VOD playlist: what airs now is what the stretched schedule says
/// (about the first date `A`, the playlist's own time `A + (now − A) · s`), each packet airs
/// at `A + (t − A) / s`, and the guide's date ranges start and last `1 / s` as long.
#[test]
fn a_scheduled_playlist_at_a_speed_is_stretched() {
    let a = unix_now().floor() as i64 - 30;
    let mut list = format!(
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"init.mp4\"\n\
         #EXT-X-DATERANGE:ID=\"e\",CLASS=\"totalblonder.program\",START-DATE=\"{}\",\
         DURATION=1320,X-TITLE=\"Episode\"\n",
        date(a + 3600)
    );
    for k in 0..120 {
        list += &format!(
            "#EXT-X-PROGRAM-DATE-TIME:{}\n#EXTINF:1,\ns{k}.mp4\n",
            date(a + k)
        );
    }
    list += "#EXT-X-ENDLIST\n";
    let (url, asked) = origin(move |p, s| match p {
        "/live.m3u8" => ok(s, list.as_bytes()),
        "/init.mp4" => ok(s, &init(1000)),
        p => {
            let k: u64 = p
                .trim_start_matches("/s")
                .trim_end_matches(".mp4")
                .parse()
                .unwrap();
            ok(s, &fragment(k * 1000, 10, 100, 100));
        }
    });
    let sent = fetch_at(&url, Duration::from_millis(1500), crate::speed::Speed::FILM);
    let s = 960.0 / 1001.0;
    // the guide: the episode an hour after A starts at A + 3600 / s and lasts 1320 / s
    let guide = sent.iter().find_map(|m| match m {
        FromFetch::Guide(r) => Some(r.clone()),
        _ => None,
    });
    let g = &guide.expect("the guide")[0];
    assert!(
        (g.start - (a as f64 + 3600.0 / s)).abs() < 1e-3,
        "{}",
        g.start
    );
    assert!((g.duration.unwrap() - 1320.0 / s).abs() < 1e-6);
    // what airs now: 30 s after A on the air, 28.77 s of the playlist's own time (segment 28)
    let first = (0..120)
        .find(|k| count(&asked, &format!("/s{k}.mp4")) > 0)
        .expect("a segment");
    assert!((27..=29).contains(&first), "segment {first} first");
    // its first packet airs at A + first / s, and the packets 0.1 s apart of their own time
    // are 0.1 / s apart on the air
    let airs: Vec<f64> = sent
        .iter()
        .filter_map(|m| match m {
            FromFetch::Packet(_, t, Some(air)) => {
                assert!((t - air).abs() < 1e-9);
                Some(*air)
            }
            _ => None,
        })
        .collect();
    assert!(airs.len() >= 10, "{} packets", airs.len());
    let want = a as f64 + f64::from(first) / s;
    assert!((airs[0] - want).abs() < 1e-3, "{} for {want}", airs[0]);
    for w in airs.windows(2) {
        assert!((w[1] - w[0] - 0.1 / s).abs() < 1e-3, "{w:?}");
    }
}
