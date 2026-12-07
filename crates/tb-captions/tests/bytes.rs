//! SCC and MCC files built from the specifications' codes, through the captioner as the bytes
//! they are, and back through the decoders: an SCC of pop-on and roll-up captions shows the
//! screens it was written for, at its time codes; an MCC's CEA-708 service shows its window.
//! Every picture is what the encoder accepts (`validate_shown`).
#![allow(missing_docs, clippy::unwrap_used)]

use tb_captions::bytes::{self, Item};
use tb_captions::ccdata;
use tb_captions::cea608::decode::Decoder as Dec608;
use tb_captions::cea608::{Channel, Field, Pair};
use tb_captions::cea708::decode::Decoder as Dec708;
use tb_captions::cea708::packet::Packer;
use tb_captions::cea708::{
    Anchor, Char708, Command, ServiceNumber, WindowDef, WindowId, WindowMap,
};
use tb_captions::schedule::Presentation;
use tb_captions::{Captioner, CaptionerCfg, FieldRate, Track};
use tb_subtitles::Millis;

/// The words of these seven-bit pairs with their parity bits, as SCC writes them.
fn words(pairs: &[(u8, u8)]) -> String {
    pairs
        .iter()
        .map(|&(a, b)| {
            let [x, y] = Pair::new(a, b).bytes();
            format!("{x:02x}{y:02x}")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Text as pairs (a space after an odd character).
fn chars(s: &str) -> Vec<(u8, u8)> {
    let b = s.as_bytes();
    b.chunks(2)
        .map(|c| (c[0], c.get(1).copied().unwrap_or(0)))
        .collect()
}

/// Feeds a parsed byte file to a captioner and decodes CC1 and service 1 at `times` (ms),
/// 29.97 Hz interlaced pictures.
fn screens(p: &bytes::Parsed, times: &[i64]) -> Vec<(String, String)> {
    let mut c = Captioner::new(CaptionerCfg::new(vec![
        Track::primary(Presentation::PopOn),
        Track::secondary(Presentation::PopOn),
    ]))
    .unwrap();
    for (at, item) in &p.items {
        match item {
            Item::Pairs { field, pairs } => {
                let f = if *field == 0 { Field::One } else { Field::Two };
                assert_eq!(c.add_608(f, *at, pairs), 0, "late at {at}");
            }
            Item::Dtvcc(k) => {
                assert!(c.add_dtvcc(*at, k.clone()) < 18, "late at {at}");
            }
        }
    }
    let mut d1 = Dec608::new(Channel::Cc1);
    let mut s1 = Dec708::new(ServiceNumber::PRIMARY);
    let mut out = Vec::new();
    let mut got = Vec::new();
    let mut p = 0u64;
    for &t in times {
        let until = FieldRate::NTSC.field_periods(Millis(t)) as u64;
        while p < until {
            c.picture(2, Some(true), &mut out);
            tb_m2v_syntax::captions::validate_shown(&out, 4, 2, 2).unwrap();
            for x in ccdata::constructs(&out) {
                match x.ty {
                    0 if x.valid => {
                        d1.feed(x.data);
                    }
                    2 | 3 => {
                        s1.feed(x.valid, x.ty, x.data);
                    }
                    _ => {}
                }
            }
            p += 2;
        }
        got.push((d1.text(), s1.svc.text()));
    }
    got
}

#[test]
fn an_scc_of_pop_on_and_roll_up_captions() {
    // pop-on (CTA-608-E B.8.3): RCL, ENM, a PAC of row 15, the text, EOC at 00:00:02;00 (the
    // load is sent from 00:00:01;00, one pair a frame); EDM at 00:00:04;00 clears it
    let mut load = vec![(0x14, 0x20), (0x14, 0x20), (0x14, 0x2E), (0x14, 0x2E)];
    load.extend([(0x14, 0x70), (0x14, 0x70)]);
    load.extend(chars("HELLO SCC"));
    // roll-up (B.8.1): RU2, CR, PAC of row 15, text; a second row rolls the first up
    let row = |t: &str| {
        let mut v = vec![(0x14, 0x25), (0x14, 0x25), (0x14, 0x2D), (0x14, 0x2D)];
        v.extend([(0x14, 0x70), (0x14, 0x70)]);
        v.extend(chars(t));
        v
    };
    let scc = format!(
        "Scenarist_SCC V1.0\n\n\
         00:00:01;00\t{}\n\n\
         00:00:02;00\t{}\n\n\
         00:00:04;00\t{}\n\n\
         00:00:05;00\t{}\n\n\
         00:00:06;00\t{}\n\n\
         00:00:08;00\t{}\n",
        words(&load),
        words(&[(0x14, 0x2F), (0x14, 0x2F)]),
        words(&[(0x14, 0x2C), (0x14, 0x2C)]),
        words(&row("ROLL")),
        words(&row("UP")),
        words(&[(0x14, 0x2C), (0x14, 0x2C)]),
    );
    let p = bytes::parse(&scc).unwrap();
    assert_eq!(p.errors, vec![]);
    let s = screens(&p, &[1900, 2200, 3900, 4200, 5500, 7000, 8200]);
    let cc1: Vec<&str> = s.iter().map(|x| x.0.as_str()).collect();
    assert_eq!(cc1[0], "", "loaded, not shown before its EOC");
    assert_eq!(cc1[1].trim(), "HELLO SCC");
    assert_eq!(cc1[2].trim(), "HELLO SCC");
    assert_eq!(cc1[3], "", "erased at 4 s");
    assert_eq!(cc1[4].trim(), "ROLL");
    let rolled: Vec<&str> = cc1[5].lines().map(str::trim).collect();
    assert_eq!(rolled, ["ROLL", "UP"]);
    assert_eq!(cc1[6], "");
}

/// A packet of commands for service 1.
fn service_1(cmds: &[Command]) -> Vec<u8> {
    let mut packer = Packer::new(
        ServiceNumber::PRIMARY,
        cmds.iter().map(Command::bytes).collect(),
    );
    packer.next_packet(64).unwrap().bytes().to_vec()
}

/// An MCC line: the time code and the frame's ancillary packet with these constructs (padded
/// to the 20 of a 29.97 Hz frame), in plain hex.
fn mcc_line(tc: &str, cons: &[[u8; 3]]) -> String {
    let mut cc = cons.to_vec();
    while cc.len() < 20 {
        cc.push([0xFA, 0, 0]);
    }
    let mut cdp = vec![0x96, 0x69, 0, 0x4F, 0x43, 0x00, 0x01, 0x72, 0xE0 | 20];
    for c in &cc {
        cdp.extend_from_slice(c);
    }
    cdp.extend_from_slice(&[0x74, 0x00, 0x01, 0x00]);
    cdp[2] = cdp.len() as u8;
    let mut a = vec![0x61, 0x01, cdp.len() as u8];
    a.extend_from_slice(&cdp);
    a.push(0);
    let hex: String = a.iter().map(|b| format!("{b:02X}")).collect();
    format!("{tc}\t{hex}")
}

/// The DTVCC constructs of a packet (header first, sequence 0).
fn dtvcc(packet: &[u8]) -> Vec<[u8; 3]> {
    packet
        .chunks(2)
        .enumerate()
        .map(|(i, p)| [if i == 0 { 0xFF } else { 0xFE }, p[0], p[1]])
        .collect()
}

#[test]
fn an_mcc_of_a_cea708_service_and_its_cea608() {
    let def = WindowDef {
        id: WindowId::ZERO,
        priority: 0,
        anchor: Anchor::BottomCenter,
        relative: false,
        av: 74,
        ah: 105,
        rows: 1,
        cols: 32,
        row_lock: true,
        col_lock: true,
        visible: true,
        window_style: 2,
        pen_style: 1,
    };
    let mut show = vec![
        Command::DefineWindow(def),
        Command::SetCurrentWindow(WindowId::ZERO),
    ];
    show.extend(
        "MCC 708"
            .chars()
            .map(|c| Command::Char(Char708::from_char(c).unwrap())),
    );
    let clear = [Command::DeleteWindows(WindowMap(0xFF))];
    // frame 1: the window and its text, and CC1 in field 1 (roll-up "608"); frame 2 s later:
    // the window deleted
    let mut f1 = vec![[0xFC, 0x94, 0x25], [0xFD, 0x80, 0x80]];
    f1.extend(dtvcc(&service_1(&show)));
    let mut cc1 = vec![(0x14, 0x2D), (0x14, 0x70)];
    cc1.extend(chars("608"));
    let mut lines = vec![mcc_line("00:00:01;00", &f1)];
    for (k, (a, b)) in cc1.iter().enumerate() {
        let [x, y] = Pair::new(*a, *b).bytes();
        lines.push(mcc_line(&format!("00:00:01;{:02}", k + 1), &[[0xFC, x, y]]));
    }
    lines.push(mcc_line("00:00:03;00", &dtvcc(&service_1(&clear))));
    let mcc = format!(
        "File Format=MacCaption_MCC V1.0\n\n\
         ///////////////////////////////////////////////////////////////////////////////////\n\
         // Computer Prompting and Captioning Company\n\
         ///////////////////////////////////////////////////////////////////////////////////\n\n\
         UUID=4A9F6F3E-8A2B-4F0E-9C51-0B1F5E0D7A11\nCreation Program=totalblonder test\n\
         Time Code Rate=30DF\n\n{}\n",
        lines.join("\n")
    );
    let p = bytes::parse(&mcc).unwrap();
    assert_eq!(p.errors, vec![]);
    assert!(p.has_dtvcc && p.has_608[0]);
    let s = screens(&p, &[900, 1600, 2900, 3200]);
    assert_eq!(s[0].1, "");
    assert_eq!(s[1].1.trim(), "MCC 708");
    assert_eq!(s[1].0.trim(), "608");
    assert_eq!(s[2].1.trim(), "MCC 708");
    assert_eq!(s[3].1, "", "deleted at 3 s");
}
