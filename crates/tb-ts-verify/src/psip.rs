//! ATSC PSIP tables of A/65 §6 (p.23-82): MGT, TVCT/CVCT, STT, EIT, ETT; their field checks.

use crate::bytes::{Rd, descriptors};
use crate::mss;
use crate::psi::{ac3_desc, caption_desc};
use crate::report::Sink;
use crate::rules::Rule;

/// One table type of the MGT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MgtEntry {
    pub(crate) table_type: u16,
    pub(crate) pid: u16,
    pub(crate) version: u8,
    pub(crate) bytes: u32,
}

/// What a table_type names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum TableType {
    Tvct { current: bool },
    Cvct { current: bool },
    ChannelEtt,
    Dccsct,
    Eit(u8),
    EventEtt(u8),
    Rrt(u8),
    Private,
    Dcct(u8),
    Reserved,
}

impl TableType {
    pub(crate) fn of(t: u16) -> TableType {
        match t {
            0x0000 => TableType::Tvct { current: true },
            0x0001 => TableType::Tvct { current: false },
            0x0002 => TableType::Cvct { current: true },
            0x0003 => TableType::Cvct { current: false },
            0x0004 => TableType::ChannelEtt,
            0x0005 => TableType::Dccsct,
            0x0100..=0x017F => TableType::Eit((t - 0x0100) as u8),
            0x0200..=0x027F => TableType::EventEtt((t - 0x0200) as u8),
            0x0301..=0x03FF => TableType::Rrt((t - 0x0300) as u8),
            0x0400..=0x0FFF => TableType::Private,
            0x1400..=0x14FF => TableType::Dcct((t - 0x1400) as u8),
            _ => TableType::Reserved,
        }
    }

    pub(crate) fn name(self) -> String {
        match self {
            TableType::Tvct { current } => format!("TVCT{}", if current { "" } else { " next" }),
            TableType::Cvct { current } => format!("CVCT{}", if current { "" } else { " next" }),
            TableType::ChannelEtt => "channel ETT".into(),
            TableType::Dccsct => "DCCSCT".into(),
            TableType::Eit(k) => format!("EIT-{k}"),
            TableType::EventEtt(k) => format!("ETT-{k}"),
            TableType::Rrt(r) => format!("RRT region {r}"),
            TableType::Private => "user private table".into(),
            TableType::Dcct(k) => format!("DCCT {k}"),
            TableType::Reserved => "reserved table_type".into(),
        }
    }
}

/// Parses the MGT and checks its header and table types.
pub(crate) fn parse_mgt(d: &[u8], ext: u16, sink: &mut Sink) -> Option<Vec<MgtEntry>> {
    let p = Some(0x1FFB);
    if ext != 0 {
        sink.emit(Rule::MgtHeader, p, || {
            format!("MGT table_id_extension 0x{ext:04X} (shall be 0x0000)")
        });
    }
    let end = d.len().checked_sub(4)?;
    let mut r = Rd::new(d.get(9..end)?);
    let n = r.u16()?;
    if !(2..=370).contains(&n) {
        sink.emit(Rule::MgtHeader, p, || {
            format!("tables_defined {n} outside 2 to 370 (cable)")
        });
    }
    let mut v = Vec::new();
    for _ in 0..n {
        let (Some(tt), Some(pid), Some(ver), Some(bytes), Some(dl)) =
            (r.u16(), r.u16(), r.u8(), r.u32(), r.u16())
        else {
            sink.emit(Rule::SectSyntax, p, || {
                format!("MGT table loop of {n} entries runs past the section")
            });
            return None;
        };
        let dl = usize::from(dl & 0x0FFF);
        match r.take(dl) {
            Some(ds) => {
                if descriptors(ds).is_err() {
                    sink.emit(Rule::DescLoop, p, || {
                        format!("MGT table_type 0x{tt:04X}: descriptors overrun their loop")
                    });
                }
            }
            None => {
                sink.emit(Rule::SectSyntax, p, || {
                    format!("MGT table_type 0x{tt:04X}: table_type_descriptors_length {dl} runs past the section")
                });
                return None;
            }
        }
        v.push(MgtEntry {
            table_type: tt,
            pid: pid & 0x1FFF,
            version: ver & 0x1F,
            bytes,
        });
    }
    if let Some(dl) = r.u16() {
        let dl = usize::from(dl & 0x0FFF);
        if r.take(dl).is_none() {
            sink.emit(Rule::SectSyntax, p, || {
                format!("MGT descriptors_length {dl} runs past the section")
            });
        }
    }
    // Table types and PIDs.
    let mut seen_types = std::collections::BTreeSet::new();
    for e in &v {
        let tt = TableType::of(e.table_type);
        if tt == TableType::Reserved {
            sink.emit(Rule::MgtTableType, p, || {
                format!("table_type 0x{:04X} is reserved", e.table_type)
            });
        }
        if !seen_types.insert(e.table_type) {
            sink.emit(Rule::MgtTableType, p, || {
                format!("table_type 0x{:04X} listed twice", e.table_type)
            });
        }
        match tt {
            TableType::Eit(_) | TableType::EventEtt(_) | TableType::ChannelEtt => {
                if e.pid == 0x1FFB {
                    sink.emit(Rule::MgtTableType, p, || {
                        format!("{} on PID 0x1FFB", tt.name())
                    });
                }
                if v.iter()
                    .any(|o| o.table_type != e.table_type && o.pid == e.pid)
                {
                    sink.emit(Rule::MgtTableType, p, || {
                        format!(
                            "{} PID 0x{:04X} is also the PID of another table type",
                            tt.name(),
                            e.pid
                        )
                    });
                }
            }
            TableType::Tvct { .. } | TableType::Cvct { .. } | TableType::Rrt(_)
                if e.pid != 0x1FFB =>
            {
                sink.emit(Rule::MgtTableType, p, || {
                    format!("{} on PID 0x{:04X} (shall be 0x1FFB)", tt.name(), e.pid)
                });
            }
            _ => {}
        }
    }
    Some(v)
}

/// A service_location_descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sld {
    pub(crate) pcr_pid: u16,
    pub(crate) elems: Vec<(u8, u16, u32)>,
}

/// One virtual channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Channel {
    pub(crate) name: String,
    pub(crate) major: u16,
    pub(crate) minor: u16,
    pub(crate) tsid: u16,
    pub(crate) program: u16,
    pub(crate) etm: u8,
    pub(crate) hidden: bool,
    pub(crate) service_type: u8,
    pub(crate) source_id: u16,
    pub(crate) sld: Option<Sld>,
    /// Its component_list_descriptors (A/71 §6), in loop order.
    pub(crate) clists: Vec<ComponentList>,
}

/// The format_identifier of a stream type that an ATSC standard defines: "GA94" (A/71 §6).
pub(crate) const GA94: u32 = 0x4741_3934;

/// One component of a component_list_descriptor (A/71 Table 6.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Component {
    pub(crate) stream_type: u8,
    pub(crate) format_identifier: u32,
    /// stream_info_details(): length_of_details bytes.
    pub(crate) details: Vec<u8>,
}

/// A component_list_descriptor (A/71 §6, Table 6.1): the stream types a receiver needs to
/// present a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ComponentList {
    /// The alternate flag: false for the primary set, true for the alternate set.
    pub(crate) alternate: bool,
    pub(crate) components: Vec<Component>,
}

/// The stream_info_details() of E-AC-3 (stream_type 0x87) on service_type 0x07, as far as the
/// checks use it (A/53-6 §7.2.9, Table 7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Eac3Details {
    /// fscod, as in the E-AC-3 syncframes (A/52 §E2.3.1.4).
    pub(crate) fscod: u8,
    /// The most audio channels the service might carry, LFE counted.
    pub(crate) max_channels: u8,
}

impl ComponentList {
    /// Whether the list names `stream_type`.
    pub(crate) fn has(&self, stream_type: u8) -> bool {
        self.components.iter().any(|c| c.stream_type == stream_type)
    }

    /// The E-AC-3 stream_info_details of the list, when it lists stream_type 0x87 with at
    /// least the byte of Table 7.1 (A/53-6 §7.2.9).
    pub(crate) fn eac3(&self) -> Option<Eac3Details> {
        let c = self.components.iter().find(|c| c.stream_type == 0x87)?;
        let b = *c.details.first()?;
        Some(Eac3Details {
            fscod: b >> 6,
            max_channels: b & 0x0F,
        })
    }
}

impl Channel {
    pub(crate) fn number(&self) -> String {
        if self.major & 0x3F0 == 0x3F0 {
            format!(
                "{}",
                (u32::from(self.major & 0xF) << 10) | u32::from(self.minor)
            )
        } else {
            format!("{}.{}", self.major, self.minor)
        }
    }
}

fn short_name(b: &[u8], what: &str, sink: &mut Sink) -> String {
    let units: Vec<u16> = b
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    let n = units.iter().position(|&u| u == 0).unwrap_or(units.len());
    let mut bad = None;
    if n == 0 {
        bad = Some("empty".to_string());
    } else if units[n..].iter().any(|&u| u != 0) {
        bad = Some("characters after the 0x0000 padding".to_string());
    }
    let name = match String::from_utf16(&units[..n]) {
        Ok(s) => s,
        Err(_) => {
            bad = Some("an unpaired UTF-16 surrogate".to_string());
            String::from_utf16_lossy(&units[..n])
        }
    };
    if let Some(why) = bad {
        sink.emit(Rule::VctShortName, Some(0x1FFB), || {
            format!("{what}: short_name has {why}")
        });
    }
    name
}

/// Parses a TVCT (0xC8) or CVCT (0xC9) section and checks its channel fields.
pub(crate) fn parse_vct(d: &[u8], sink: &mut Sink) -> Option<Vec<Channel>> {
    let p = Some(0x1FFB);
    let cable = d[0] == 0xC9;
    let end = d.len().checked_sub(4)?;
    let mut r = Rd::new(d.get(9..end)?);
    let n = r.u8()?;
    let mut v = Vec::new();
    for k in 0..n {
        let Some(c) = r.take(32) else {
            sink.emit(Rule::SectSyntax, p, || {
                format!("VCT channel {k} of {n} runs past the section")
            });
            return None;
        };
        let major = (u16::from(c[14] & 0x0F) << 6) | u16::from(c[15] >> 2);
        let minor = (u16::from(c[15] & 3) << 8) | u16::from(c[16]);
        let what = format!("channel {major}.{minor}");
        let name = short_name(&c[..14], &what, sink);
        let modulation = c[17];
        let carrier = u32::from_be_bytes([c[18], c[19], c[20], c[21]]);
        let tsid = u16::from_be_bytes([c[22], c[23]]);
        let program = u16::from_be_bytes([c[24], c[25]]);
        let etm = c[26] >> 6;
        let hidden = c[26] & 0x10 != 0;
        let service_type = c[27] & 0x3F;
        let source_id = u16::from_be_bytes([c[28], c[29]]);
        let dl = usize::from(u16::from_be_bytes([c[30], c[31]]) & 0x03FF);
        let Some(ds) = r.take(dl) else {
            sink.emit(Rule::SectSyntax, p, || {
                format!("{what}: descriptors_length {dl} runs past the section")
            });
            return None;
        };
        let mut sld = None;
        let mut clists = Vec::new();
        match descriptors(ds) {
            Err(at) => sink.emit(Rule::DescLoop, p, || {
                format!("{what}: descriptor at offset {at} overruns the loop")
            }),
            Ok(list) => {
                for (t, b) in list {
                    match t {
                        0xA0 => {
                            let _ = mss::decode(
                                b,
                                &format!("{what} extended_channel_name"),
                                0x1FFB,
                                sink,
                            );
                        }
                        0xA1 => {
                            let mut rr = Rd::new(b);
                            let parsed = (|| {
                                let pcr = rr.u16()? & 0x1FFF;
                                let ne = rr.u8()?;
                                let mut elems = Vec::new();
                                for _ in 0..ne {
                                    let st = rr.u8()?;
                                    let pid = rr.u16()? & 0x1FFF;
                                    let l = rr.u24()?;
                                    elems.push((st, pid, l));
                                }
                                Some(Sld {
                                    pcr_pid: pcr,
                                    elems,
                                })
                            })();
                            match parsed {
                                Some(s) => sld = Some(s),
                                None => sink.emit(Rule::DescLoop, p, || {
                                    format!("{what}: service_location_descriptor shorter than its elements")
                                }),
                            }
                        }
                        0xBB => {
                            if let Some(l) = component_list(b, &what, service_type, sink) {
                                clists.push(l);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        check_clist_instances(&clists, &what, service_type, program != 0, sink);
        // Field checks.
        let mut bad: Vec<String> = Vec::new();
        let active = program != 0;
        if active && (modulation == 0 || (0x06..=0x7F).contains(&modulation)) {
            bad.push(format!("modulation_mode 0x{modulation:02X} is reserved"));
        }
        if etm == 3 {
            bad.push("ETM_location 11 is reserved".into());
        }
        if service_type == 0 {
            bad.push("service_type 0x00 is reserved".into());
        }
        if !cable && source_id == 0 {
            bad.push("source_id 0 is reserved in a TVCT".into());
        }
        if !active && !hidden {
            bad.push("inactive channel (program_number 0) is not hidden".into());
        }
        for m in bad {
            sink.emit(Rule::VctFields, p, || format!("{what}: {m}"));
        }
        if carrier != 0 {
            sink.emit(Rule::VctCarrier, p, || {
                format!("{what}: carrier_frequency {carrier} (shall be 0)")
            });
        }
        let range_ok = if cable {
            (major < 1000 && minor < 1000) || major & 0x3F0 == 0x3F0
        } else {
            (1..=99).contains(&major)
                && minor <= 999
                && (!matches!(service_type, 0x02 | 0x03) || (1..=99).contains(&minor))
                && (service_type != 0x01 || minor == 0)
        };
        if !range_ok {
            sink.emit(Rule::VctNumber, p, || {
                format!(
                    "{} channel number {major}/{minor} (service_type 0x{service_type:02X}) outside the allowed ranges",
                    if cable { "CVCT" } else { "TVCT" }
                )
            });
        }
        if !cable && active && service_type != 0x01 && sld.is_none() {
            sink.emit(Rule::VctSldMissing, p, || {
                format!("{what}: active TVCT channel without service_location_descriptor")
            });
        }
        v.push(Channel {
            name,
            major,
            minor,
            tsid,
            program,
            etm,
            hidden,
            service_type,
            source_id,
            sld,
            clists,
        });
    }
    if let Some(dl) = r.u16() {
        let dl = usize::from(dl & 0x03FF);
        if r.take(dl).is_none() {
            sink.emit(Rule::SectSyntax, p, || {
                format!("VCT additional_descriptors_length {dl} runs past the section")
            });
        }
    }
    Some(v)
}

/// Parses a component_list_descriptor body (A/71 §6, Table 6.1) and checks its syntax, its
/// stream types and, on service_type 0x07, the E-AC-3 stream_info_details (A/53-6 §7.2.9).
/// `None` when it holds no alternate/component_count byte.
fn component_list(
    b: &[u8],
    what: &str,
    service_type: u8,
    sink: &mut Sink,
) -> Option<ComponentList> {
    let p = Some(0x1FFB);
    let mut bad: Vec<String> = Vec::new();
    if b.len() > 253 {
        bad.push(format!("descriptor_length {} (at most 253)", b.len()));
    }
    let mut r = Rd::new(b);
    let Some(first) = r.u8() else {
        sink.emit(Rule::VctClistSyntax, p, || {
            format!("{what}: component_list_descriptor of 0 bytes")
        });
        return None;
    };
    let alternate = first & 0x80 != 0;
    let count = first & 0x7F;
    if !(1..=36).contains(&count) {
        bad.push(format!("component_count {count} (1 to 36)"));
    }
    let mut components = Vec::new();
    for i in 0..count {
        let head = (|| Some((r.u8()?, r.u32()?, r.u8()?)))();
        let Some((stream_type, format_identifier, len)) = head else {
            bad.push(format!("component {i} of {count} runs past the descriptor"));
            break;
        };
        if len > 246 {
            bad.push(format!(
                "stream_type 0x{stream_type:02X}: length_of_details {len} (at most 246)"
            ));
        }
        let Some(details) = r.take(usize::from(len)) else {
            bad.push(format!(
                "stream_type 0x{stream_type:02X}: stream_info_details run past the descriptor"
            ));
            break;
        };
        components.push(Component {
            stream_type,
            format_identifier,
            details: details.to_vec(),
        });
    }
    if r.left() > 0 && bad.is_empty() {
        bad.push(format!("{} bytes after the last component", r.left()));
    }
    for m in bad {
        sink.emit(Rule::VctClistSyntax, p, || {
            format!("{what}: component_list_descriptor: {m}")
        });
    }
    for (i, c) in components.iter().enumerate() {
        let st = c.stream_type;
        if components[..i].iter().any(|d| d.stream_type == st) {
            sink.emit(Rule::VctClistTypeDup, p, || {
                format!("{what}: component_list_descriptor lists stream_type 0x{st:02X} twice")
            });
        }
        // Stream types whose use ATSC standards define: MPEG-2 video (A/53-4), AVC (A/72),
        // AC-3 and E-AC-3 (A/53-3, A/52).
        if matches!(st, 0x02 | 0x1B | 0x81 | 0x87) && c.format_identifier != GA94 {
            let f = c.format_identifier;
            sink.emit(Rule::VctClistFormatId, p, || {
                format!(
                    "{what}: component_list_descriptor stream_type 0x{st:02X} with \
                     format_identifier 0x{f:08X} (shall be 0x47413934, \"GA94\")"
                )
            });
        }
        if st == 0x87 && service_type == 0x07 {
            eac3_details(&c.details, what, sink);
        }
        // A/71 §6: length_of_details is that of the stream_info_details() "defined for the
        // associated stream_type value". A/72 Part 2:2014 §6.3, Table 6.1 defined one for
        // AVC (and contradicts itself on its length); ATSC withdrew Part 2 in 2023 (A/72-3
        // Amend. 1 §1.3) for A/53-3:2023, which defines none. So 0 is not wrong: a note.
        if st == 0x1B && service_type == 0x07 && c.details.is_empty() {
            sink.emit(Rule::VctClistAvcDetails, p, || {
                format!(
                    "{what}: stream_type 0x1B with length_of_details 0: no standard in force \
                     defines its details (A/72 Part 2 did; withdrawn in 2023)"
                )
            });
        }
    }
    Some(ComponentList {
        alternate,
        components,
    })
}

/// Checks the E-AC-3 stream_info_details of a service_type 0x07 channel (A/53-6 §7.2.9,
/// Table 7.1): one byte in this edition, reserved bit 1, max_channels 1 to 8 (at most 7.1,
/// A/53-6 §7.2). fscod is compared with the stream (pes.rs).
fn eac3_details(d: &[u8], what: &str, sink: &mut Sink) {
    let mut bad: Vec<String> = Vec::new();
    if d.len() != 1 {
        bad.push(format!("length_of_details {} (1 in A/53-6:2013)", d.len()));
    }
    if let Some(&b) = d.first() {
        if b & 0x10 == 0 {
            bad.push("the reserved bit is 0 (shall be 1)".into());
        }
        let m = b & 0x0F;
        if !(1..=8).contains(&m) {
            bad.push(format!("max_channels {m} (1 to 8: at most 7.1)"));
        }
    }
    for m in bad {
        sink.emit(Rule::VctClistEac3, Some(0x1FFB), || {
            format!("{what}: E-AC-3 stream_info_details: {m}")
        });
    }
}

/// The component_list_descriptor instances of one channel (A/71 §4, §6, §6.1): one or two on
/// an active channel of service_type 0x07; at most two; with two, one primary and one
/// alternate; with one, the primary. A channel of another service type (other than 0x09,
/// which may carry them, A/71 §5) gets a note.
fn check_clist_instances(
    clists: &[ComponentList],
    what: &str,
    service_type: u8,
    active: bool,
    sink: &mut Sink,
) {
    let p = Some(0x1FFB);
    if service_type == 0x07 && active && clists.is_empty() {
        sink.emit(Rule::VctClistMissing, p, || {
            format!("{what}: service_type 0x07 without a component_list_descriptor")
        });
    }
    if !clists.is_empty() && !matches!(service_type, 0x07 | 0x09) {
        sink.emit(Rule::VctClistOther, p, || {
            format!(
                "{what}: component_list_descriptor on service_type 0x{service_type:02X} \
                 (receivers that do not know it ignore it)"
            )
        });
    }
    let alternates = clists.iter().filter(|l| l.alternate).count();
    let bad = match clists.len() {
        0 => None,
        1 if alternates == 1 => Some("its one component_list_descriptor has alternate 1".into()),
        1 => None,
        2 if alternates != 1 => Some(format!(
            "two component_list_descriptors, both with alternate {}",
            u8::from(alternates == 2)
        )),
        2 => None,
        n => Some(format!("{n} component_list_descriptors (at most 2)")),
    };
    if let Some(m) = bad {
        sink.emit(Rule::VctClistInstances, p, || format!("{what}: {m}"));
    }
}

/// The STT's fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Stt {
    pub(crate) system_time: u32,
    pub(crate) gps_utc_offset: u8,
}

/// Parses and checks an STT.
pub(crate) fn parse_stt(d: &[u8], h_ext: u16, h_version: u8, sink: &mut Sink) -> Option<Stt> {
    let p = Some(0x1FFB);
    if h_ext != 0 || h_version != 0 {
        sink.emit(Rule::SttHeader, p, || {
            format!("STT table_id_extension 0x{h_ext:04X}, version_number {h_version} (shall be 0 and 0)")
        });
    }
    let end = d.len().checked_sub(4)?;
    let mut r = Rd::new(d.get(9..end)?);
    let st = r.u32()?;
    let off = r.u8()?;
    let ds = r.u16()?;
    let day = (ds >> 8) & 0x1F;
    let hour = ds & 0xFF;
    if hour > 18 || (day == 0 && hour != 0) {
        sink.emit(Rule::SttDs, p, || {
            format!("daylight_saving: DS_day_of_month {day}, DS_hour {hour}")
        });
    }
    if off != 18 {
        sink.emit(Rule::SttGpsUtc, p, || format!("GPS_UTC_offset {off} s"));
    }
    if descriptors(r.rest()).is_err() {
        sink.emit(Rule::DescLoop, p, || {
            "STT descriptors overrun the section".into()
        });
    }
    Some(Stt {
        system_time: st,
        gps_utc_offset: off,
    })
}

/// One event of an EIT.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Event {
    pub(crate) id: u16,
    pub(crate) start: u32,
    pub(crate) len: u32,
    pub(crate) etm: u8,
}

/// Parses an EIT section; checks titles, descriptors and the order within the section.
pub(crate) fn parse_eit(
    d: &[u8],
    pid: u16,
    source: u16,
    sink: &mut Sink,
    advisories: &mut Vec<RegionRating>,
) -> Option<Vec<Event>> {
    let p = Some(pid);
    let end = d.len().checked_sub(4)?;
    let mut r = Rd::new(d.get(9..end)?);
    let n = r.u8()?;
    let mut v: Vec<Event> = Vec::new();
    for k in 0..n {
        let (Some(id), Some(start), Some(x), Some(tl)) = (r.u16(), r.u32(), r.u24(), r.u8()) else {
            sink.emit(Rule::SectSyntax, p, || {
                format!("EIT source {source}: event {k} of {n} runs past the section")
            });
            return None;
        };
        let what = format!("EIT source {source} event {}", id & 0x3FFF);
        let Some(title) = r.take(usize::from(tl)) else {
            sink.emit(Rule::SectSyntax, p, || {
                format!("{what}: title runs past the section")
            });
            return None;
        };
        let _ = mss::decode(title, &format!("{what} title"), pid, sink);
        let Some(dl) = r.u16() else {
            sink.emit(Rule::SectSyntax, p, || {
                format!("{what}: event runs past the section")
            });
            return None;
        };
        let dl = usize::from(dl & 0x0FFF);
        let Some(ds) = r.take(dl) else {
            sink.emit(Rule::SectSyntax, p, || {
                format!("{what}: descriptors_length {dl} runs past the section")
            });
            return None;
        };
        match descriptors(ds) {
            Err(at) => sink.emit(Rule::DescLoop, p, || {
                format!("{what}: descriptor at offset {at} overruns the loop")
            }),
            Ok(list) => {
                for (t, b) in list {
                    match t {
                        0x86 => caption_desc(b, pid, sink),
                        0x81 => {
                            let _ = ac3_desc(b, pid, sink);
                        }
                        0x87 => advisories.extend(content_advisory(b, &what, pid, sink)),
                        0xAB => genre_desc(b, &what, pid, sink),
                        _ => {}
                    }
                }
            }
        }
        let ev = Event {
            id: id & 0x3FFF,
            start,
            len: x & 0x0F_FFFF,
            etm: ((x >> 20) & 3) as u8,
        };
        if let Some(prev) = v.last()
            && u64::from(ev.start) < u64::from(prev.start) + u64::from(prev.len)
        {
            let (pe, ps, pl) = (prev.id, prev.start, prev.len);
            sink.emit(Rule::EitOrder, p, || {
                format!(
                    "{what} starts at {} before the end of event {pe} ({ps} + {pl} s)",
                    ev.start
                )
            });
        }
        v.push(ev);
    }
    Some(v)
}

/// Checks a genre_descriptor body (A/65 §6.9.13 Table 6.38, p.79). No stream this checker
/// reads carries a DCC Selection Code Table, so an attribute is a code of Table 6.20 (p.58):
/// 0x20 to 0xAD.
fn genre_desc(b: &[u8], what: &str, pid: u16, sink: &mut Sink) {
    let p = Some(pid);
    let Some(&first) = b.first() else {
        sink.emit(Rule::DescGenre, p, || {
            format!("{what}: genre_descriptor is empty")
        });
        return;
    };
    if first & 0xE0 != 0xE0 {
        sink.emit(Rule::DescGenre, p, || {
            format!("{what}: genre_descriptor reserved bits are not '111'")
        });
    }
    let n = usize::from(first & 0x1F);
    if n == 0 || b.len() != 1 + n {
        sink.emit(Rule::DescGenre, p, || {
            format!(
                "{what}: genre_descriptor attribute_count {n} with length {} (shall be 1 to 31, length 1 + count)",
                b.len()
            )
        });
    }
    for &a in b.iter().skip(1) {
        if !(0x20..=0xAD).contains(&a) {
            sink.emit(Rule::DescGenre, p, || {
                format!("{what}: genre attribute 0x{a:02X} is not a code of A/65 Table 6.20")
            });
        }
    }
}

/// Parses an ETT: its ETM_id (the text is decoded for the syntax checks).
pub(crate) fn parse_ett(d: &[u8], pid: u16, sink: &mut Sink) -> Option<u32> {
    let end = d.len().checked_sub(4)?;
    let mut r = Rd::new(d.get(9..end)?);
    let id = r.u32()?;
    let _ = mss::decode(r.rest(), &format!("ETM 0x{id:08X}"), pid, sink);
    Some(id)
}

/// What an RRT defines: its region and the values_defined of each dimension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rrt {
    pub(crate) region: u8,
    pub(crate) values: Vec<u8>,
}

/// Parses an RRT (A/65 Table 6.10) and checks its syntax.
pub(crate) fn parse_rrt(d: &[u8], ext: u16, pid: u16, sink: &mut Sink) -> Option<Rrt> {
    let p = Some(pid);
    let region = (ext & 0xFF) as u8;
    let what = format!("RRT region {region}");
    let bad = |sink: &mut Sink, m: String| sink.emit(Rule::RrtSyntax, p, || m);
    if ext >> 8 != 0xFF {
        bad(
            sink,
            format!(
                "{what}: the reserved byte of table_id_extension is 0x{:02X}, not 0xFF",
                ext >> 8
            ),
        );
    }
    if region == 0 {
        bad(sink, format!("{what}: rating_region 0 shall not be used"));
    }
    let end = d.len().checked_sub(4)?;
    let mut r = Rd::new(d.get(8..end)?);
    let short = |sink: &mut Sink| {
        sink.emit(Rule::RrtSyntax, p, || {
            format!("RRT region {region}: runs past the section")
        })
    };
    // protocol_version: PSIP-PROTOCOL-VERSION checks it for every PSIP table
    if r.u8().is_none() {
        short(sink);
        return None;
    }
    let text = |r: &mut Rd<'_>, name: &str, sink: &mut Sink| -> Option<String> {
        let n = usize::from(r.u8()?);
        let t = r.take(n)?;
        Some(mss::decode(t, &format!("{what} {name}"), pid, sink))
    };
    if text(&mut r, "rating_region_name_text", sink).is_none() {
        short(sink);
        return None;
    }
    let Some(nd) = r.u8() else {
        short(sink);
        return None;
    };
    if nd == 0 {
        bad(sink, format!("{what}: dimensions_defined 0"));
    }
    let mut values = Vec::new();
    for k in 0..nd {
        if text(&mut r, "dimension_name_text", sink).is_none() {
            short(sink);
            return None;
        }
        let Some(b) = r.u8() else {
            short(sink);
            return None;
        };
        let nv = b & 0x0F;
        if nv == 0 {
            bad(sink, format!("{what}: dimension {k}: values_defined 0"));
        }
        for j in 0..nv {
            let (Some(a), Some(t)) = (
                text(&mut r, "abbrev_rating_value_text", sink),
                text(&mut r, "rating_value_text", sink),
            ) else {
                short(sink);
                return None;
            };
            if j == 0 && !(a.is_empty() && t.is_empty()) {
                bad(
                    sink,
                    format!(
                        "{what}: dimension {k}: value 0 must have null strings, has {a:?} / {t:?}"
                    ),
                );
            }
        }
        values.push(nv);
    }
    let Some(dl) = r.u16() else {
        short(sink);
        return None;
    };
    let dl = usize::from(dl & 0x03FF);
    if r.take(dl).is_none() {
        short(sink);
        return None;
    }
    if !r.rest().is_empty() {
        bad(sink, format!("{what}: bytes after the descriptors"));
    }
    Some(Rrt { region, values })
}

/// One region's rating in a content advisory: (dimension, value) pairs.
pub(crate) type RegionRating = (u8, Vec<(u8, u8)>);

/// Parses a content_advisory_descriptor's payload (A/65 Table 6.27) and checks its syntax.
pub(crate) fn content_advisory(
    b: &[u8],
    what: &str,
    pid: u16,
    sink: &mut Sink,
) -> Vec<RegionRating> {
    let p = Some(pid);
    let mut out: Vec<RegionRating> = Vec::new();
    let mut r = Rd::new(b);
    let short = |sink: &mut Sink| {
        sink.emit(Rule::AdvisorySyntax, p, || {
            format!("{what}: content_advisory_descriptor runs past its length")
        })
    };
    let Some(h) = r.u8() else {
        short(sink);
        return out;
    };
    let n = h & 0x3F;
    if !(1..=8).contains(&n) {
        sink.emit(Rule::AdvisorySyntax, p, || {
            format!("{what}: rating_region_count {n}")
        });
    }
    for _ in 0..n {
        let (Some(region), Some(nd)) = (r.u8(), r.u8()) else {
            short(sink);
            return out;
        };
        let mut dims = Vec::new();
        for _ in 0..nd {
            let (Some(dim), Some(v)) = (r.u8(), r.u8()) else {
                short(sink);
                return out;
            };
            dims.push((dim, v & 0x0F));
        }
        if !dims.windows(2).all(|w| w[0].0 < w[1].0) {
            sink.emit(Rule::AdvisorySyntax, p, || {
                format!("{what}: region {region}: rating dimensions not in increasing order")
            });
        }
        let Some(dl) = r.u8() else {
            short(sink);
            return out;
        };
        if dl > 80 {
            sink.emit(Rule::AdvisorySyntax, p, || {
                format!("{what}: region {region}: rating_description_length {dl}")
            });
        }
        let Some(t) = r.take(usize::from(dl)) else {
            short(sink);
            return out;
        };
        if !t.is_empty() {
            let _ = mss::decode(
                t,
                &format!("{what} region {region} rating_description_text"),
                pid,
                sink,
            );
        }
        if out.iter().any(|(g, _)| *g == region) {
            sink.emit(Rule::AdvisorySyntax, p, || {
                format!("{what}: region {region} twice")
            });
        }
        out.push((region, dims));
    }
    if !r.rest().is_empty() {
        sink.emit(Rule::AdvisorySyntax, p, || {
            format!("{what}: bytes after the last region")
        });
    }
    out
}
