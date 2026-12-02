//! What the patch is made of: the one binary it applies to, the instruction it replaces, the
//! words that must surround it, and the program that runs on the unit (`pokeword`, built from
//! `tools/tablepatch/pokeword.S`) with its parameter block filled in.
//!
//! Every number here is the one `tools/tablepatch/apply.py` uses; that tool's tests hold them
//! to the firmware's binary, and `crates/totalblonder/tests/table_patch.rs` runs what this
//! module produces in the emulator against that binary.

use super::sha256::{hex, sha256};

/// The program that runs on the unit, as committed: `tools/tablepatch/build.py` requires this
/// file to be what `pokeword.S` assembles to, checks its disassembly (one store outside its
/// own stack, followed by the cache flushes) and runs every state of it in the emulator.
pub(crate) const TOOL: &[u8] = include_bytes!(env!("TB_POKEWORD"));
/// Its size and SHA-256, as `build.py` prints them: the file is built by Nix (`nix/eqam.nix`,
/// named by `TB_POKEWORD`), and a build that gives other bytes fails the tests here.
#[cfg(test)]
const TOOL_SHA256: &str = "05ce7eed52f4be640e696aea6ed17d23f53e38e3469245083a2edb7756dd6a90";
/// Where its parameter block starts in the file.
const PARAMS: usize = 0x220;
const MAGIC: u32 = 0x504B_5744;
/// Check pairs the parameter block has room for.
const NCHK: usize = 20;
/// Probe addresses the parameter block has room for, and the number this module asks.
pub(crate) const NPROBE: usize = 24;

/// `/bin/mux_sync` of firmware 1.1.13: its size and SHA-256.
pub(crate) const MUX_SYNC_SIZE: usize = 114_000;
const MUX_SYNC_SHA256: &str = "30e63ff3b1566657586ee6fcfff64530274854483961d048a6296788e4b54c61";
/// What `/proc/version` holds on 1.1.13 (compared with runs of white space as one space).
pub(crate) const PROC_VERSION: &str = "2.6.26-rc6 (rsv@linux2.blondertongue) (gcc version 3.4.6) #11804 PREEMPT Thu May 14 16:01:07 EDT 2015";
/// What `/etc/version` holds on 1.1.13 (compared the same way).
pub(crate) const ETC_VERSION: &str = "Altera/nios2 Version 3.2.0 -- Thu May 14 09:43:40 EDT 2015";

/// `slli r6,r2,2`: the length of the table's `memset` as the firmware has it, `count * 4`.
pub const OLD_WORD: u32 = 0x100C_90BA;
/// `muli r6,r2,2312`: the length as it should be, `count * 0x908`, the whole table.
pub const NEW_WORD: u32 = 0x1182_4224;
/// The instruction's offset in the text (file offset 0x40 more).
const SITE: u32 = 0x1494;
/// The bFLT header at the start of the program's region, as six little-endian words.
const HEADER: [u32; 6] = [
    0x544C_4662,
    0x0400_0000,
    0x5000_0000,
    0x4022_0100,
    0xB09F_0100,
    0xB0C4_0100,
];
/// Words of the text that must be as in the file: (offset, word, target of the call). A call
/// is relocated when the program is loaded: in RAM its word is
/// `((start of text + target) >> 2) << 6`.
const CONTEXT: [(u32, u32, Option<u32>); 10] = [
    (0x053C, 0x2110_8004, None), // addi r4,r4,16896: the table's size, low half
    (0x1484, 0x0001_41C0, Some(0x141C)), // call mode()
    (0x1488, 0xD880_0005, None),
    (0x148C, 0x8009_883A, None),
    (0x1490, 0x0001_4240, Some(0x1424)), // call count()
    (0x1498, 0x1023_883A, None),
    (0x149C, 0xB809_883A, None),
    (0x14A0, 0x000B_883A, None),
    (0x14A4, 0x0025_883A, None),
    (0x14A8, 0x000C_3200, Some(0xC320)), // call memset()
];
/// The size of the mapping that holds the table (`malloc(0x24200)`).
const TABLE_MAP: u32 = 0x25000;
/// The allocator's size word in front of the records, and so the table's end in its mapping.
const TABLE_HDR: u32 = 0x24204;
/// The least size of the program's own region (text, data, stack).
const TEXT_MIN: u32 = 0x2D000;
/// A record, the offset of its first program slot's counter, and a program slot.
const RECORD: u32 = 0x908;
const SLOT0: u32 = 200;
const SLOT: u32 = 0x84;
/// The allocator's block that holds the table: stray writes up to its end hit nothing else
/// (docs/notes/corruption-48.md §10.1).
const BLOCK: u32 = 0x40000;
/// The most elementary streams a program slot has room for: a counter above it means the
/// slot's entries have run past the slot.
pub(crate) const SLOT_ENTRIES: u32 = 16;

/// What this crate's own unit tests serve as `/bin/mux_sync`: the firmware's binary is not
/// in the repository. It exists only in the test build of this crate; the server and the
/// test against the emulated unit (`crates/totalblonder/tests/table_patch.rs`) have the real
/// check alone.
#[cfg(test)]
pub(crate) const TEST_STAND_IN: &[u8] = b"stand-in for /bin/mux_sync in tb-eqam's unit tests";

/// Whether `raw` is the `mux_sync` binary the patch was made for.
pub(crate) fn is_mux_sync(raw: &[u8]) -> bool {
    #[cfg(test)]
    if raw == TEST_STAND_IN {
        return true;
    }
    raw.len() == MUX_SYNC_SIZE && hex(&sha256(raw)) == MUX_SYNC_SHA256
}

/// Whether the tool's image may write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Mode word 0: the tool checks and reports; it cannot write, whatever its arguments.
    CheckOnly,
    /// Mode word 1: the tool writes when it is also started with its one argument.
    MayWrite,
}

/// Where the patch goes in one running `mux_sync`, from its address map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    /// The address of the instruction.
    pub site: u32,
    /// (address, word) pairs that must hold before the site is looked at.
    pub checks: Vec<(u32, u32)>,
    /// Addresses of the program-slot counters read back.
    pub probes: [u32; NPROBE],
    /// The start of the table's mapping.
    pub table: u32,
}

impl Target {
    /// The target in a process with these mapped regions (`start`, `end`), or `None` when the
    /// map is not the one of 1.1.13's `mux_sync`: exactly one region of the table's size and
    /// exactly one other region large enough for the program. Every address the tool will
    /// touch is inside one of the two.
    pub(crate) fn of(regions: &[(u32, u32)]) -> Option<Target> {
        let size = |r: &&(u32, u32)| r.1.checked_sub(r.0);
        let mut tables = regions.iter().filter(|r| size(r) == Some(TABLE_MAP));
        let mut texts = regions
            .iter()
            .filter(|r| size(r).is_some_and(|s| s >= TEXT_MIN && s != TABLE_MAP));
        let (table, text) = (tables.next()?, texts.next()?);
        if tables.next().is_some() || texts.next().is_some() {
            return None;
        }
        if !text.0.is_multiple_of(4) || !table.0.is_multiple_of(4) {
            return None;
        }
        // (the sizes above bound every sum below: no address leaves its region)
        let code = text.0.checked_add(0x40)?;
        let mut checks: Vec<(u32, u32)> = HEADER
            .iter()
            .zip(0u32..)
            .map(|(w, i)| (text.0 + 4 * i, *w))
            .collect();
        for (off, word, call) in CONTEXT {
            let word = match call {
                Some(target) => (code.checked_add(target)? >> 2) << 6,
                None => word,
            };
            checks.push((code + off, word));
        }
        checks.push((table.0, TABLE_HDR));
        let rec0 = table.0 + 4;
        let mut probes = [0u32; NPROBE];
        let addresses = (0..16)
            .map(|r| rec0 + r * RECORD + SLOT0)
            .chain((1..8).map(|k| rec0 + SLOT0 + k * SLOT))
            .chain([rec0 + 8 * RECORD + SLOT0 + SLOT]);
        for (p, a) in probes.iter_mut().zip(addresses) {
            *p = a;
        }
        let t = Target {
            site: code + SITE,
            checks,
            probes,
            table: table.0,
        };
        let inside = |a: u32, r: &(u32, u32)| a.is_multiple_of(4) && a >= r.0 && a < r.1;
        let ok = inside(t.site, text)
            && t.checks
                .iter()
                .all(|(a, _)| inside(*a, text) || inside(*a, table))
            && t.probes.iter().all(|a| inside(*a, table))
            && t.checks.len() <= NCHK;
        ok.then_some(t)
    }

    /// The tool with its parameter block filled in for this target.
    pub(crate) fn image(&self, mode: Mode) -> Vec<u8> {
        let mode = match mode {
            Mode::CheckOnly => 0,
            Mode::MayWrite => 1,
        };
        let mut words = vec![
            MAGIC,
            mode,
            self.site,
            OLD_WORD,
            NEW_WORD,
            self.checks.len() as u32,
            NPROBE as u32,
        ];
        for i in 0..NCHK {
            let (a, w) = self.checks.get(i).copied().unwrap_or((0, 0));
            words.extend([a, w]);
        }
        words.extend(self.probes);
        let mut image = TOOL.to_vec();
        for (i, w) in words.into_iter().enumerate() {
            let at = PARAMS + 4 * i;
            if let Some(slot) = image.get_mut(at..at + 4) {
                slot.copy_from_slice(&w.to_le_bytes());
            }
        }
        image
    }

    /// What the counters the tool read back say about the table.
    pub(crate) fn reading(&self, counters: &[u32]) -> TableReading {
        let end = u64::from(self.table) + u64::from(TABLE_HDR);
        let block = u64::from(self.table) + u64::from(BLOCK);
        let mut r = TableReading::default();
        for (addr, count) in self.probes.iter().zip(counters) {
            r.largest_counter = r.largest_counter.max(*count);
            if *count > SLOT_ENTRIES {
                // where this program slot writes its next entry
                let front = u64::from(*addr) + 4 + 8 * u64::from(*count);
                r.past_end_bytes = r.past_end_bytes.max(front.saturating_sub(end));
                r.past_block |= front >= block;
            }
        }
        r
    }
}

/// What the probed counters of the table say (16 records' first program slot, record 1's
/// next seven and record 9's second: the ones the unit's line-ups have used).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TableReading {
    /// The largest counter. A cleared table holds at most 16 in each; with the firmware's
    /// defect a streaming program's grows by its number of elementary streams every pass.
    pub largest_counter: u32,
    /// How far past the table's end the furthest of these program slots writes its next
    /// entry, in bytes (0: inside the table).
    pub past_end_bytes: u64,
    /// That position is past the 256 KB block the table sits in: the writes land in memory
    /// that is not `mux_sync`'s.
    pub past_block: bool,
}

impl TableReading {
    /// Every probed counter is what a cleared table can hold: the patched instruction is
    /// doing its work.
    pub fn cleared(&self) -> bool {
        self.largest_counter <= SLOT_ENTRIES
    }
}

/// The one line the tool prints: `PKWD <state> <site word> <aux> <probe word>...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Line {
    /// `O` the old instruction is there, `A` the new one, `W` written, `C` a context check
    /// failed, `X` some other word at the site, `M` a bad parameter block, `F` the store did
    /// not read back.
    pub state: char,
    /// The word at the site now (state `C`: the word that failed its check).
    pub site_word: u32,
    /// State `C`: the index of the failed pair. State `W`: the site word before the write.
    pub aux: u32,
    /// The words at the probe addresses.
    pub probes: Vec<u32>,
}

/// The tool's line in `text`, if there is one.
pub(crate) fn parse_line(text: &str) -> Option<Line> {
    text.lines().find_map(|l| {
        let mut parts = l.trim().split(' ');
        if parts.next() != Some("PKWD") {
            return None;
        }
        let state = parts.next()?;
        let mut cs = state.chars();
        let state = cs.next().filter(char::is_ascii_uppercase)?;
        if cs.next().is_some() {
            return None;
        }
        let words: Option<Vec<u32>> = parts
            .map(|w| {
                (w.len() == 8 && w.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
                    .then(|| u32::from_str_radix(w, 16).ok())
                    .flatten()
            })
            .collect();
        let words = words?;
        (words.len() >= 2 && words.len() <= 2 + NPROBE).then(|| Line {
            state,
            site_word: words[0],
            aux: words[1],
            probes: words[2..].to_vec(),
        })
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The live unit's map (docs/notes/corruption-48.md §9).
    pub(crate) const LIVE_MAP: [(u32, u32); 4] = [
        (0x003c_0000, 0x003e_5000),
        (0x005f_5000, 0x005f_6000),
        (0x0062_4000, 0x0062_7000),
        (0x00ec_0000, 0x00f0_0000),
    ];

    fn word(b: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
    }

    /// The embedded tool is the file `build.py` verified, and its parameter block is where
    /// this module writes it: the magic once, at the offset, and nothing filled in.
    #[test]
    fn the_embedded_tool_is_the_built_one() {
        assert_eq!(TOOL.len(), 844);
        assert_eq!(hex(&sha256(TOOL)), TOOL_SHA256);
        let magic = MAGIC.to_le_bytes();
        let at: Vec<usize> = (0..TOOL.len() - 3)
            .filter(|i| TOOL[*i..*i + 4] == magic)
            .collect();
        assert_eq!(at, [PARAMS]);
        let block = 4 * (7 + 2 * NCHK + NPROBE);
        assert!(TOOL[PARAMS + 4..PARAMS + block].iter().all(|b| *b == 0));
        // (the block is the end of the text; 16 bytes of data follow)
        assert_eq!(PARAMS + block + 16, TOOL.len());
    }

    /// The target on the live unit's map: the addresses of §9 and §10, and the write that was
    /// made there by hand (`wrote 0x11824224 over 0x100c90ba at 0xec14d4`).
    #[test]
    fn the_target_on_the_live_map() {
        let t = Target::of(&LIVE_MAP).unwrap();
        assert_eq!(t.site, 0x00ec_14d4);
        assert_eq!(t.table, 0x003c_0000);
        assert_eq!(t.checks.len(), 17);
        assert_eq!(t.checks[0], (0x00ec_0000, 0x544C_4662));
        assert_eq!(t.checks[16], (0x003c_0000, 0x24204));
        // the three calls, relocated to the load address
        let call = |target: u32| ((0x00ec_0040 + target) >> 2) << 6;
        assert_eq!(t.checks[7], (0x00ec_0040 + 0x1484, call(0x141C)));
        assert_eq!(t.checks[10], (0x00ec_0040 + 0x1490, call(0x1424)));
        assert_eq!(t.checks[15], (0x00ec_0040 + 0x14A8, call(0xC320)));
        // the counters §9 read: record 0 slots 0 and 1, record 8 slot 0
        assert_eq!(t.probes[0], 0x003c_00cc);
        assert_eq!(t.probes[16], 0x003c_0150);
        assert_eq!(t.probes[8], 0x003c_490c);
        assert_eq!(t.probes[23], 0x003c_0004 + 8 * 0x908 + 200 + 0x84);
    }

    #[test]
    fn a_map_that_is_not_mux_syncs_gives_no_target() {
        let with = |extra: (u32, u32)| {
            let mut m = LIVE_MAP.to_vec();
            m.push(extra);
            Target::of(&m)
        };
        assert!(with((0x0070_0000, 0x0070_1000)).is_some());
        // a second region of the table's size, a second program-sized region
        assert!(with((0x0070_0000, 0x0072_5000)).is_none());
        assert!(with((0x0070_0000, 0x0074_0000)).is_none());
        // none of either
        assert!(Target::of(&LIVE_MAP[1..]).is_none());
        assert!(Target::of(&LIVE_MAP[..3]).is_none());
        assert!(Target::of(&[]).is_none());
        // a region that ends before it starts, or at the top of the address space
        assert!(with((0x0080_0000, 0x0070_0000)).is_some());
        assert!(
            Target::of(&[(0xfff0_0000, 0xfff0_0000 + 0x2D000 - 1), LIVE_MAP[0]]).is_none(),
            "too small for the program"
        );
        assert!(Target::of(&[(2, 0x2D002), LIVE_MAP[0]]).is_none());
    }

    /// The image is the tool with only its parameter block changed, laid out as `pokeword.S`
    /// reads it; the two modes differ in the mode word alone.
    #[test]
    fn the_image_is_the_tool_with_its_parameters() {
        let t = Target::of(&LIVE_MAP).unwrap();
        let check = t.image(Mode::CheckOnly);
        let write = t.image(Mode::MayWrite);
        assert_eq!(check.len(), TOOL.len());
        assert_eq!(check[..PARAMS], TOOL[..PARAMS]);
        assert_eq!(check[TOOL.len() - 16..], TOOL[TOOL.len() - 16..]);
        let differing: Vec<usize> = (0..check.len())
            .filter(|i| check[*i] != write[*i])
            .collect();
        assert_eq!(differing, [PARAMS + 4]);
        assert_eq!((word(&check, PARAMS + 4), word(&write, PARAMS + 4)), (0, 1));
        assert_eq!(word(&check, PARAMS), MAGIC);
        assert_eq!(word(&check, PARAMS + 8), t.site);
        assert_eq!(word(&check, PARAMS + 12), OLD_WORD);
        assert_eq!(word(&check, PARAMS + 16), NEW_WORD);
        assert_eq!(word(&check, PARAMS + 20), 17);
        assert_eq!(word(&check, PARAMS + 24), 24);
        for (i, (a, w)) in t.checks.iter().enumerate() {
            assert_eq!(word(&check, PARAMS + 28 + 8 * i), *a);
            assert_eq!(word(&check, PARAMS + 32 + 8 * i), *w);
        }
        assert_eq!(word(&check, PARAMS + 28 + 8 * 17), 0);
        for (i, a) in t.probes.iter().enumerate() {
            assert_eq!(word(&check, PARAMS + 28 + 8 * NCHK + 4 * i), *a);
        }
    }

    /// The counters the live unit had on 2026-12-02 (corruption-48 §9) read as that section
    /// reads them: the next entry at 0x3e9cdc, 23,256 bytes past the table's end.
    #[test]
    fn the_reading_of_an_overrun_table() {
        let t = Target::of(&LIVE_MAP).unwrap();
        let mut c = [0u32; NPROBE];
        assert!(t.reading(&c).cleared());
        c[0] = 16;
        assert_eq!(
            t.reading(&c),
            TableReading {
                largest_counter: 16,
                past_end_bytes: 0,
                past_block: false
            }
        );
        c[0] = 0x5350;
        c[16] = 0x5371;
        c[8] = 0x817;
        let r = t.reading(&c);
        assert_eq!((r.largest_counter, r.past_end_bytes), (0x5371, 23_256));
        assert!(!r.cleared() && !r.past_block);
        c[16] = 0x9000;
        assert!(t.reading(&c).past_block);
        c[16] = u32::MAX;
        assert!(t.reading(&c).past_block, "no sum overflows");
    }

    #[test]
    fn the_tools_line() {
        let l = parse_line("/tmp/pokeword\r\nPKWD O 100c90ba 00000000 11111111 22222222\r\n/> ")
            .unwrap();
        assert_eq!(
            (l.state, l.site_word, l.aux, l.probes.as_slice()),
            ('O', 0x100c_90ba, 0, &[0x1111_1111, 0x2222_2222][..])
        );
        assert_eq!(parse_line("PKWD M 00000000 00000000").unwrap().state, 'M');
        for bad in [
            "",
            "PKWD",
            "PKWD O",
            "PKWD O 100c90ba",
            "PKWD o 100c90ba 00000000",
            "PKWD OO 100c90ba 00000000",
            "PKWD O 100C90BA 00000000",
            "PKWD O 100c90b 00000000",
            "PKWD O 100c90ba  00000000",
            "PKWD O +00c90ba 00000000",
            "xPKWD O 100c90ba 00000000",
        ] {
            assert_eq!(parse_line(bad), None, "{bad:?}");
        }
        let long = format!("PKWD A{}", " 00000000".repeat(2 + NPROBE + 1));
        assert_eq!(parse_line(&long), None);
    }

    #[test]
    fn only_the_right_binary_is_mux_sync() {
        assert!(!is_mux_sync(&[]));
        assert!(!is_mux_sync(&vec![0; MUX_SYNC_SIZE]));
    }
}
