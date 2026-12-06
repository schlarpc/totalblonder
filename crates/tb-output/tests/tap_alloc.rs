//! The virtual tuner's tap on the mux thread (SPEC §13.6) allocates nothing per packet: once
//! its viewers have joined, `Port::feed` over a carrier's packets (PAT, PMTs, streams, PSIP
//! that it rewrites: MGT, CVCT, EIT; nulls; rings full and not) makes no allocation, and neither does `Port::poll` while nobody
//! joins. A counting global allocator counts the allocations made on this thread.
#![allow(
    unsafe_code,
    reason = "a global allocator that counts; it forwards to the system allocator"
)]
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use tb_output::tap::{Viewer, port};

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static COUNT: Cell<u64> = const { Cell::new(0) };
}

struct Counting;

fn note() {
    // `try_with`: the allocator also runs while a thread is torn down.
    let _ = COUNTING.try_with(|on| {
        if on.get() {
            let _ = COUNT.try_with(|c| c.set(c.get() + 1));
        }
    });
}

// SAFETY: every call is forwarded unchanged to the system allocator, which upholds the
// contract of `GlobalAlloc`; the counting touches only thread-local cells.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note();
        // SAFETY: the caller's contract is passed on to the system allocator.
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` came from `System` with this layout (see `alloc`, `realloc`).
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note();
        // SAFETY: the caller's contract is passed on to the system allocator.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note();
        // SAFETY: `ptr` came from `System` with this layout; the caller's contract is passed on.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: Counting = Counting;

/// Runs `f` with the counter on; the allocations it made.
fn counted(f: impl FnOnce()) -> u64 {
    let before = COUNT.with(Cell::get);
    COUNTING.with(|c| c.set(true));
    f();
    COUNTING.with(|c| c.set(false));
    COUNT.with(Cell::get) - before
}

/// A section with syntax and its CRC, in one packet of `pid`.
fn psi(pid: u16, table_id: u8, ext: u16, body: &[u8]) -> [u8; 188] {
    let len = 5 + body.len() + 4;
    let mut s = vec![
        table_id,
        0xB0 | (len >> 8) as u8,
        len as u8,
        (ext >> 8) as u8,
        ext as u8,
        0xC1,
        0,
        0,
    ];
    s.extend_from_slice(body);
    let crc = tb_ts::crc32_mpeg2(&s);
    s.extend_from_slice(&crc.to_be_bytes());
    let mut p = [0xFF; 188];
    p[..5].copy_from_slice(&[0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0]);
    p[5..5 + s.len()].copy_from_slice(&s);
    p
}

/// A CVCT channel (A/65 Table 6.8) of `program`, source_id `program`, no descriptor.
fn channel(program: u8) -> Vec<u8> {
    let mut c = vec![0, b'T', 0, b'V', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    c.extend_from_slice(&[
        0xF0, 0x50, program, 0x05, 0, 0, 0, 0, 0x00, 0x01, 0, program,
    ]);
    c.extend_from_slice(&[0x0D, 0xC2, 0, program, 0xFC, 0x00]);
    c
}

fn es(pid: u16, pusi: bool) -> [u8; 188] {
    let mut p = [0xAA; 188];
    p[..4].copy_from_slice(&[
        0x47,
        (pid >> 8) as u8 | if pusi { 0x40 } else { 0 },
        pid as u8,
        0x10,
    ]);
    p
}

#[test]
fn the_tap_allocates_nothing_per_packet() {
    let pat = psi(0, 0x00, 1, &[0, 1, 0xE0, 0x30, 0, 2, 0xE0, 0x40]);
    let pmt1 = psi(
        0x30,
        0x02,
        1,
        &[
            0xE0, 0x31, 0xF0, 0, 0x02, 0xE0, 0x31, 0xF0, 0, 0x81, 0xE0, 0x34, 0xF0, 0,
        ],
    );
    let pmt2 = psi(
        0x40,
        0x02,
        2,
        &[0xE0, 0x41, 0xF0, 0, 0x02, 0xE0, 0x41, 0xF0, 0],
    );
    let mut vct = vec![0, 2];
    vct.extend(channel(1));
    vct.extend(channel(2));
    vct.extend_from_slice(&[0xFC, 0x00]);
    let vct = psi(0x1FFB, 0xC9, 0x0001, &vct);
    let eit = [0, 0]; // protocol_version, no event
    let eit1 = psi(0x1D00, 0xCB, 1, &eit);
    let eit2 = psi(0x1D00, 0xCB, 2, &eit);
    let mgt = psi(
        0x1FFB,
        0xC7,
        0,
        &[
            0, 0, 2, // tables_defined
            0x00, 0x02, 0xFF, 0xFB, 0xE0, 0, 0, 0, 60, 0xF0, 0, // the CVCT
            0x01, 0x00, 0xFD, 0x00, 0xE0, 0, 0, 0, 30, 0xF0, 0, // EIT-0
            0xF0, 0,
        ],
    );
    let carrier = [
        pat,
        pmt1,
        pmt2,
        es(0x31, true),
        es(0x31, false),
        es(0x34, true),
        es(0x41, true),
        mgt,
        vct,
        eit1,
        eit2,
        es(0x1FFF, false),
    ];
    let (j, mut port) = port(4);
    // viewers join (allocations of the joining: the rings, the channel, the list)
    let (v1, mut c1) = Viewer::new(1, 1024);
    let (v2, c2) = Viewer::new(2, 16);
    j.join(v1).unwrap();
    j.join(v2).unwrap();
    assert!(port.poll());
    let mut out = Vec::with_capacity(1024 * 188);
    let n = counted(|| {
        for _ in 0..20_000 {
            for p in &carrier {
                port.feed(p);
            }
            port.poll();
        }
    });
    assert_eq!(n, 0, "allocations on the mux thread");
    // viewer 1 read some; viewer 2 never did and dropped
    assert!(c1.pop(&mut out, 1024) > 0);
    // (and the PSIP was made: an MGT and EIT-0 of viewer 1's channel among what it read)
    let pids: Vec<u16> = out
        .chunks(188)
        .map(|q| u16::from_be_bytes([q[1] & 0x1F, q[2]]))
        .collect();
    assert!(pids.contains(&0x1D00), "{pids:?}");
    assert!(
        out.chunks(188)
            .any(|q| u16::from_be_bytes([q[1] & 0x1F, q[2]]) == 0x1FFB && q[5] == 0xC7)
    );
    assert!(c2.dropped() > 0);
}
