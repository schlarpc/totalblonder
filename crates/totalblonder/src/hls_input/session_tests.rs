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
    let (tx, rx) = channel();
    let stop = Arc::new(AtomicBool::new(false));
    let slot = Slot::all().next().unwrap();
    let c = Http::new(url).unwrap();
    let f = Fetcher::new(
        slot,
        (url.clone(), None),
        c,
        tx,
        stop.clone(),
        InputStats::default(),
    );
    let t = std::thread::spawn(move || f.run());
    std::thread::sleep(d);
    stop.store(true, Ordering::Relaxed);
    t.join().unwrap();
    rx.try_iter().collect()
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
