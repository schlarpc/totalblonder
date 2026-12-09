//! Every key of the configuration file and what a reload does when it changes (SPEC §13.4):
//! the table [`KEYS`], and the keys two files differ in ([`changed_keys`]).
//!
//! Keys are named as the schema walk names them (`carrier[].program[].video.max_kbps`), with
//! the keys a program inherits folded to their `[defaults]` name (`defaults.video.max_kbps`):
//! a key means the same at each of its three levels. A test walks the schema and holds this
//! table to it (`config::tests::every_key_has_a_reload_class`), so a new key cannot be left
//! out.

/// What a reload does with a changed key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Rebuilt into the tables (names, the guide, ratings): each changed table's version steps
    /// by one at its next cycle. No viewer impact.
    Tables,
    /// Applied in place by the thread that uses it (statmux limits and weights, importance,
    /// the overload governor, the captions: `crate::captions`): no viewer impact but what
    /// the change itself is.
    InPlace,
    /// Applied through the program's encoder switch (SPEC §12.1): the new encoder first, the
    /// old stream ends cleanly, the video PID never runs dry. The program freezes for about
    /// a second; other programs are not touched. Where the PMT's video entry changes with it
    /// (the codec, an H.264 level, the caption service descriptor), the new PMT applies from
    /// the new stream's first access unit (SPEC §7.8).
    Switch,
    /// A program's audio tracks: each track added, coded anew or taken off goes on air at its
    /// own frame, the PMT (and the CVCT) changing with it (SPEC §7.8, §13.4); the other
    /// tracks and the video are not touched.
    Track,
    /// The inputs and a program's inputs (SPEC §9.6, §13.4): an input's socket and decoder
    /// made or ended, a program attached to a running input or detached from it. A program
    /// whose input changes goes down its fallback chain as from a failed input (a freeze for
    /// `hold`, then its standby input or the slate at the next GOP) and comes back up on the
    /// new input once it has delivered for `promote_after`; programs a running input keeps
    /// feeding are not touched.
    Input,
    /// A program's passthrough (SPEC §9.4, §13.4): what it opts in (its video, each track)
    /// and its gates' settings. Its passthrough is made anew at a safe point, on new queues
    /// to the hub and the audio thread: its input's session ends through the old gates first
    /// (a passing stream leaves passthrough through its normal switch, its statmux claim
    /// released by it), the program goes down its fallback chain and comes back up
    /// transcoding its input with the decoder's hold of what it now opts in, and the new
    /// gates may pass after their settle time. An MPEG-2 program whose video opts in or out
    /// switches its encoder (the dry margin it keeps free, the PMT's STD_descriptor); a track
    /// that opts in holds its ceiling in the flexible audio budget. Other programs are not
    /// touched.
    Gates,
    /// Programs added to a running carrier, taken off one, or moved (to another carrier, or
    /// to another number on its carrier: one taken off and one added, the service's channel
    /// and `source_id` the same), SPEC §13.4. A new program's tables go with its first
    /// picture, a key frame; one taken off ends its streams cleanly, then its tables go, and
    /// its PIDs rest 5 s before another program takes them. The other programs' streams are
    /// not touched (with the statmux, their rates make room for a new program first).
    Member,
    /// Carriers added or taken off (SPEC §13.4). A new carrier's mux, its thread, its socket
    /// on its interface's pacer, its self-check, its tables and its statmux controller are
    /// made before anything is applied; its programs join it as programs a reload adds. A
    /// carrier taken off has its programs taken off first (each ends its streams cleanly),
    /// then its last tables go, then its stream stops and its socket is closed. Other
    /// carriers are not touched. The modulator's supervisor follows (report mode writes
    /// nothing; `--reload --dry-run` lists the writes of apply mode). A running carrier
    /// whose `destination`, `tsid`, interface or rate changes is made anew in one reload
    /// of two steps: it is taken off, and comes back as a carrier added once its old stream
    /// has ended; the PCR interval and the null floor are every carrier's, so every carrier
    /// is made anew for them.
    Carrier,
    /// The modulator's supervisor, beside the signal path (SPEC §10.2, §13.4): its desired
    /// state and the program table's settings are taken in place; any other setting (its
    /// address, mode, RF plan; on and off) ends it and starts it again as at a start of the
    /// server. Within every guard of the supervisor either way: report mode writes nothing;
    /// apply mode writes the box back to the plan, all of it, after the drift is confirmed
    /// and within the write limits. `--reload --dry-run` lists the writes first. A reload
    /// makes no write a restart with the same file would not make.
    Modulator,
    /// Beside the signal path (SPEC §13.4): telemetry's exporters, the control API's
    /// listener, the state file. The part is made anew
    /// while the old one serves, then replaces it whole; what cannot be made fails the reload
    /// with nothing changed. No carrier, table or stream is touched, and no thread that
    /// keeps the stream's time waits for it.
    Beside,
    /// Not applied while running: the reload is refused, nothing changes, and the key is
    /// named with this reason. A restart applies it.
    Restart(&'static str),
}

impl Effect {
    /// What viewers see of a key of this class set, changed or taken out, in a few words
    /// (GUIDE §15's table "What each change does to viewers" has the whole of it).
    pub fn impact(self, change: Change) -> &'static str {
        match (self, change) {
            (Effect::Tables, _) => "nothing on air; the tables change within a second",
            (Effect::InPlace, _) => "nothing on air",
            (Effect::Switch, _) => "that program freezes or goes black for about 1 s",
            (Effect::Track, _) => "that track: a short audio gap",
            (Effect::Input, _) => {
                "that input's programs freeze for about 1 s, then show standby or the slate \
                 for at least 3 s"
            }
            (Effect::Gates, _) => {
                "that program freezes for about 1 s, then shows standby or the slate for a few \
                 seconds"
            }
            (Effect::Member, Change::Added) => "a new channel; TVs list it after a scan",
            (Effect::Member, Change::Removed) => "that channel goes off the air",
            (Effect::Member, Change::Changed) => {
                "that channel goes off the air and comes back; TVs may need a scan"
            }
            (Effect::Carrier, Change::Added) => "a new carrier; TVs list its channels after a scan",
            (Effect::Carrier, Change::Removed) => "every channel on that carrier goes off the air",
            (Effect::Carrier, Change::Changed) => {
                "that carrier's channels are off the air for about 5 s"
            }
            (Effect::Modulator, _) => "nothing on air",
            (Effect::Beside, _) => "nothing on air",
            (Effect::Restart(_), _) => "needs a restart",
        }
    }

    /// The name of the class, as the docs' table and the reload's report say it.
    pub fn name(self) -> &'static str {
        match self {
            Effect::Tables => "tables",
            Effect::InPlace => "in place",
            Effect::Switch => "switch",
            Effect::Track => "track",
            Effect::Input => "input",
            Effect::Gates => "gates",
            Effect::Member => "member",
            Effect::Carrier => "carrier",
            Effect::Modulator => "modulator",
            Effect::Beside => "beside",
            Effect::Restart(_) => "restart",
        }
    }
}

/// A key (or, ending in `.*`, every key under a table) and its effect.
#[derive(Debug, Clone, Copy)]
pub struct KeyRule {
    /// The key, folded (`defaults.video.max_kbps`); `x.*` covers every key under `x`.
    pub key: &'static str,
    /// What a reload does when it changes.
    pub effect: Effect,
}

const fn r(key: &'static str, effect: Effect) -> KeyRule {
    KeyRule { key, effect }
}

use Effect::{
    Beside, Carrier, Gates, InPlace, Input, Member, Modulator, Restart, Switch, Tables, Track,
};

const TIME_BASE: Effect = Restart("it moves the output time base");
const SOCKETS: Effect = Restart("the output's sockets and pacers are made at start");
const HARDWARE: Effect = Restart("the GPU and its arenas are set up at start");
const STATMUX: Effect = Restart("turning the statmux on or off changes every carrier's rate model");
const DECODE: Effect = Restart("the decoder pool and its placement are set up at start");

/// Every key of the file and what a reload does with it. SPEC §13.4 prints this table.
pub const KEYS: &[KeyRule] = &[
    // [output]
    r("output.delay_ms", TIME_BASE),
    r(
        "output.self_check",
        Restart("each carrier's self-check is made with its mux thread"),
    ),
    r("output.interface", SOCKETS),
    r("output.interface[]", SOCKETS),
    r("output.interface[].address", SOCKETS),
    r("output.interface[].modulator_port", SOCKETS),
    r("output.interface[].multicast_ttl", InPlace),
    // [guide]
    r("guide.schedule_file", Tables),
    r("guide.length_h", Tables),
    r("guide.daylight_saving", Tables),
    // [gpu], [control], [state]
    r("gpu.index", HARDWARE),
    r("control.enabled", Beside),
    r("control.bind", Beside),
    r("control.token_file", Beside),
    r("control.ui_dir", Beside),
    r("state.file", Beside),
    // where the lineup is kept, and what the host allows it (SPEC §13.5.1): the reload that
    // changes them has read the lineup from the new place already, and checked it
    r("lineup.*", InPlace),
    r("listen.*", InPlace),
    // [tuner]
    // (viewing's settings are read by each request from the plan that runs)
    r("tuner.*", InPlace),
    // [statmux], [overload]
    r("statmux.enabled", STATMUX),
    r("overload.enabled", InPlace),
    r("overload.recover_s", InPlace),
    r("overload.ladder_1440", Switch),
    // [modulator], [modulator_plan]
    // the program-table patch: the supervisor's thread takes the new settings (turned on, a
    // check is due at once; turned off, the box is not visited again)
    r("modulator.program_table.patch", InPlace),
    r("modulator.program_table.check_interval_min", InPlace),
    r("modulator.program_table.alarm_after_h", InPlace),
    // how the modulator is reached or supervised (its address, credentials file; on and
    // off): the supervisor is ended and started again with them, as at a start
    r("modulator.*", Modulator),
    // what the box should hold, and how the supervisor makes it so (its mode, RF plan): as
    // `modulator.*`
    r("modulator_plan.*", Modulator),
    // an input's credential: the input is made anew with it
    r("input_secrets", Input),
    r("input_secrets.*", Input),
    // [telemetry]
    r("telemetry.*", Beside),
    // what a program inherits
    r("defaults.video.format", Switch),
    r("defaults.video.codec", Switch),
    r("defaults.video.max_kbps", Switch),
    r("defaults.video.min_kbps", InPlace),
    r("defaults.video.weight", InPlace),
    r("defaults.video.preset", Switch),
    r("defaults.video.threads", Switch),
    r("defaults.video.raster", Switch),
    r("defaults.video.aspect", Switch),
    r("defaults.video.film", Switch),
    r("defaults.video.ladder", Switch),
    r("defaults.video.passthrough", Gates),
    r("defaults.video.vbv_delay", Gates),
    r("defaults.audio", Track),
    r("defaults.audio[]", Track),
    r("defaults.audio[].language", Track),
    r("defaults.audio[].codec", Track),
    r("defaults.audio[].layout", Track),
    r("defaults.audio[].rate_kbps", Track),
    r("defaults.audio[].label", Tables),
    r("defaults.audio[].input_track", Track),
    r("defaults.audio[].passthrough", Gates),
    r("defaults.audio[].trusted_dialnorm", Gates),
    r("defaults.standby_input", Input),
    r("defaults.captions.from", InPlace),
    r("defaults.captions.services", InPlace),
    r("defaults.captions.services[]", InPlace),
    r("defaults.captions.services[].language", InPlace),
    r("defaults.captions.services[].input_track", InPlace),
    r("defaults.passthrough", Gates),
    r("defaults.importance", InPlace),
    // [[carrier]]
    r("carrier", Carrier),
    r("carrier[]", Carrier),
    r("carrier[].id", Carrier),
    r("carrier[].destination", Carrier),
    r("carrier[].tsid", Carrier),
    // [[carrier.program]]
    r("carrier[].program", Member),
    r("carrier[].program[]", Member),
    r("carrier[].program[].number", Member),
    r("carrier[].program[].id", Member),
    r("carrier[].program[].short_name", Tables),
    r("carrier[].program[].long_name", Tables),
    r("carrier[].program[].virtual_channel", Tables),
    r("carrier[].program[].source_id", Tables),
    r("carrier[].program[].service_type", Tables),
    r("carrier[].program[].live_input", Input),
    // [input]
    // (a file input's subtitle files: read by the captioners of the programs that have it
    // live, `crate::captioner`; the input's reader goes on)
    r("input.file[].subtitles", InPlace),
    r("input.file[].subtitles[]", InPlace),
    r("input.file[].subtitles[].path", InPlace),
    r("input.file[].subtitles[].language", InPlace),
    r("input.decode", DECODE),
    r("input.clock", Input),
    r("input.*", Input),
    // [[rating_system]]
    r("rating_system", Tables),
    r("rating_system.*", Tables),
    r("rating_system[]", Tables),
    r("rating_system[].*", Tables),
    // [tuning]
    r("tuning.output.carrier_rate_bps", Carrier),
    r("tuning.output.null_floor_share", Carrier),
    r("tuning.output.pcr_interval_ms", Carrier),
    r("tuning.gpu.*", HARDWARE),
    r("tuning.decode.ready_workers", InPlace),
    r("tuning.decode.spare_cpu_cores", InPlace),
    r("tuning.decode.*", DECODE),
    r("tuning.statmux.*", InPlace),
    r("tuning.overload.*", InPlace),
    r("tuning.passthrough.*", Gates),
    r("tuning.guide.ett_unique_extension", Tables),
    r("tuning.guide.service_location", Tables),
    r("tuning.guide.placeholders", Tables),
    r("tuning.telemetry.*", Beside),
    r("tuning.modulator.*", Modulator),
];

/// [`KEYS`] as the Markdown table SPEC §13.4 carries (`totalblonder --reload-classes-md`; a
/// check holds the document to it).
pub fn table_md() -> String {
    let mut s = String::from("| Key | Class | Why a restart |\n|---|---|---|\n");
    for r in KEYS {
        let why = match r.effect {
            Restart(w) => w,
            _ => "",
        };
        s.push_str(&format!(
            "| `{}` | {} | {} |\n",
            r.key,
            r.effect.name(),
            why
        ));
    }
    s
}

/// The keys a program inherits from its carrier and from `[defaults]`.
const INHERITED: [&str; 6] = [
    "video",
    "audio",
    "standby_input",
    "captions",
    "passthrough",
    "importance",
];

/// A key as the table names it: a program's or a carrier's inherited key under `defaults`.
pub fn fold(key: &str) -> String {
    for level in ["carrier[].program[].", "carrier[]."] {
        if let Some(rest) = key.strip_prefix(level)
            && INHERITED.iter().any(|i| {
                rest == *i
                    || rest.starts_with(&format!("{i}."))
                    || rest.starts_with(&format!("{i}[]"))
            })
        {
            return format!("defaults.{rest}");
        }
    }
    key.to_owned()
}

/// The rule of a folded key: an exact entry first, else the longest `x.*` that covers it.
pub fn rule_of(folded: &str) -> Option<&'static KeyRule> {
    KEYS.iter().find(|r| r.key == folded).or_else(|| {
        KEYS.iter()
            .filter_map(|r| {
                let p = r.key.strip_suffix(".*")?;
                let rest = folded.strip_prefix(p)?;
                (rest.starts_with('.') || rest.starts_with("[]")).then_some((p.len(), r))
            })
            .max_by_key(|(n, _)| *n)
            .map(|(_, r)| r)
    })
}

/// What a reload does when the key (as the schema walk names it, unfolded) changes. A key
/// with no rule (which the tests rule out) needs a restart.
pub fn effect_of(key: &str) -> Effect {
    rule_of(&fold(key)).map_or(Restart("the key has no reload class"), |r| r.effect)
}

/// One key two files differ in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyChange {
    /// Where, with each list element named by its id (`carrier[1].program[news].video.weight`)
    /// or its place, from 1 (`audio[1]`, the first track).
    pub at: String,
    /// The key as the schema names it (`carrier[].program[].video.weight`).
    pub key: String,
    /// What a reload does with it.
    pub effect: Effect,
    /// Whether it is set anew, changed, or taken out.
    pub change: Change,
    /// A key a program inherits, set on a carrier or in `[defaults]`, that no program takes,
    /// in the old file or the new one: each sets its own value (or, for a default, its
    /// carrier does), or there is none. Nothing on air follows from it.
    pub untaken: bool,
}

/// How a key differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Set in the new file only (an element added: a carrier, a program, an input).
    Added,
    /// Set in both, to other values.
    Changed,
    /// Set in the old file only (an element taken off).
    Removed,
}

impl Change {
    /// Its name (the report's `change`).
    pub fn name(self) -> &'static str {
        match self {
            Change::Added => "added",
            Change::Changed => "changed",
            Change::Removed => "removed",
        }
    }
}

impl KeyChange {
    /// Its place as the control API's path names it: segments (`carrier`, `1`, `program`,
    /// `news`, `short_name`).
    pub fn path(&self) -> Vec<String> {
        segments(&self.at)
    }

    /// The line a person reads: where and its class, a removal or an addition of an element
    /// said first (`removed: carrier[1].program[news] (member)`).
    pub fn line(&self) -> String {
        let element = self.at.ends_with(']');
        match (self.change, element) {
            (Change::Removed, true) => format!("removed: {} ({})", self.at, self.effect.name()),
            (Change::Added, true) => format!("added: {} ({})", self.at, self.effect.name()),
            _ => format!("{} ({})", self.at, self.effect.name()),
        }
    }

    /// A person's line for the event log: where, in words (`added carrier 5, program
    /// spirited, audio 1`), with no key path or class.
    pub fn words(&self) -> String {
        let name = |k: &str| match k {
            "rf_module" => "RF module".to_owned(),
            k => k.replace('_', " "),
        };
        let p = self.path();
        let mut parts = Vec::new();
        let mut i = 0;
        while i < p.len() {
            let k = p[i].as_str();
            let next = p.get(i + 1);
            if k == "input"
                && p.len() > i + 2
                && matches!(
                    next.map(String::as_str),
                    Some("udp" | "srt" | "rtmp" | "hls" | "file")
                )
            {
                parts.push(format!("input {}", p[i + 2]));
                i += 3;
            } else if matches!(k, "carrier" | "program" | "audio" | "rf_module")
                && let Some(id) = next
            {
                parts.push(format!("{} {id}", name(k)));
                i += 2;
            } else {
                parts.push(name(k));
                i += 1;
            }
        }
        let place = parts.join(", ");
        match (self.change, self.at.ends_with(']')) {
            (Change::Removed, true) => format!("removed {place}"),
            (Change::Added, true) => format!("added {place}"),
            _ => place,
        }
    }

    /// What viewers see, in a few words (GUIDE §15's table). A key set or taken out of an
    /// element that stays (a carrier's `tsid` given) is a change of that element, not an
    /// element added or removed (the second walkthrough read "a carrier added" for a TSID).
    /// An input added or taken off that no program uses touches nothing on air.
    pub fn impact(&self) -> &'static str {
        // (a carrier's or the defaults' value that no program takes: the owner's review of a
        // carrier's format, 2026-12-08, read "that program freezes or goes black for about
        // 1 s" while both of the carrier's programs set their own format)
        if self.untaken && !matches!(self.effect, Effect::Restart(_)) {
            return if self.at.starts_with("defaults") {
                "nothing on air; no program uses this default now"
            } else {
                "nothing on air; no program uses this carrier setting now"
            };
        }
        let element = self.at.ends_with(']');
        if self.effect == Effect::Input && element && self.change != Change::Changed {
            return "the programs that use it freeze for about 1 s, then show standby or the \
                    slate for at least 3 s";
        }
        // (the modulator's RF settings: what the box does with them once written. Until
        // 2026-12-08 every key of the plan read "nothing on air; the modulator supervisor
        // restarts", a module's modulation too)
        if self.effect == Effect::Modulator {
            let k = self.key.as_str();
            if k.ends_with(".first_rf_channel") || k.ends_with(".channel_plan") {
                return "that RF module's four carriers move to other frequencies: TVs need a scan";
            }
            if k.ends_with(".modulation") {
                return "that RF module's four carriers drop for a moment while the modulator \
                        changes them";
            }
            if k.ends_with(".level_dbmv") {
                return "the signal level changes; nothing goes off the air";
            }
        }
        let change = if element {
            self.change
        } else {
            Change::Changed
        };
        self.effect.impact(change)
    }
}

/// The segments of a key path (`carrier[1].program[news].video.weight`, or the loader's
/// `carrier.1.program.2.audio[2].rate_kbps`): its keys, and each `[x]` one more segment.
pub fn segments(at: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = at.chars();
    while let Some(c) = chars.next() {
        match c {
            '.' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            '[' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                let inner: String = chars.by_ref().take_while(|c| *c != ']').collect();
                out.push(inner);
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The keys `old` and `new` differ in: every value set, changed or taken out, and every list
/// element (a carrier, a program, an input) added or removed, which is one change of its own.
/// Elements of `carrier`, `program` and the input lists are matched by their `id`, so a
/// program's place in its carrier's list does not matter; others by their place.
pub fn changed_keys(old: &toml::Table, new: &toml::Table) -> Vec<KeyChange> {
    let mut out = Vec::new();
    table(&mut out, "", "", Some(old), Some(new));
    for c in &mut out {
        if let (Some(a), Some(b)) = (taken_in(old, c), taken_in(new, c)) {
            c.untaken = !a && !b;
        }
    }
    out
}

/// The id of a list element (`id`, a string or an integer), as a path names it.
fn id_of(t: &toml::Table) -> Option<String> {
    match t.get("id")? {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(i) => Some(i.to_string()),
        _ => None,
    }
}

/// Whether a program (or a carrier) `t` sets the value at `rest` itself: a table walked key by
/// key, anything else (a value, a list: `audio` is inherited whole) set where it is.
fn sets(t: &toml::Table, rest: &[String]) -> bool {
    let Some((first, more)) = rest.split_first() else {
        return true;
    };
    match t.get(first.as_str()) {
        None => false,
        Some(toml::Value::Table(x)) if !more.is_empty() => sets(x, more),
        Some(_) => true,
    }
}

/// For a key a program inherits, set on a carrier (`carrier[1].video.format`) or in
/// `[defaults]`: whether a program of `root` takes it (SPEC §13.5.2: a program's own value,
/// else its carrier's, else the defaults'). `None`: not such a key.
fn taken_in(root: &toml::Table, c: &KeyChange) -> Option<bool> {
    fn programs(k: &toml::Table) -> Vec<&toml::Table> {
        k.get("program").and_then(tables).unwrap_or_default()
    }
    if c.key.starts_with("carrier[].program[]") || !fold(&c.key).starts_with("defaults.") {
        return None;
    }
    let segs = segments(&c.at);
    let carriers = root.get("carrier").and_then(tables).unwrap_or_default();
    match segs.first().map(String::as_str) {
        Some("carrier") => {
            let id = segs.get(1)?;
            let rest = segs.get(2..)?;
            let Some(k) = carriers.iter().find(|k| id_of(k).as_ref() == Some(id)) else {
                return Some(false);
            };
            Some(programs(k).iter().any(|p| !sets(p, rest)))
        }
        Some("defaults") => {
            let rest = segs.get(1..)?;
            Some(
                carriers
                    .iter()
                    .any(|k| !sets(k, rest) && programs(k).iter().any(|p| !sets(p, rest))),
            )
        }
        _ => None,
    }
}

fn join(base: &str, k: &str) -> String {
    if base.is_empty() {
        k.to_owned()
    } else {
        format!("{base}.{k}")
    }
}

fn push(out: &mut Vec<KeyChange>, at: String, key: String, change: Change) {
    let effect = effect_of(&key);
    out.push(KeyChange {
        at,
        key,
        effect,
        change,
        untaken: false,
    });
}

fn change_of<T>(a: Option<T>, b: Option<T>) -> Change {
    match (a.is_some(), b.is_some()) {
        (false, _) => Change::Added,
        (_, false) => Change::Removed,
        _ => Change::Changed,
    }
}

fn table(
    out: &mut Vec<KeyChange>,
    at: &str,
    key: &str,
    a: Option<&toml::Table>,
    b: Option<&toml::Table>,
) {
    let empty = toml::Table::new();
    let (a, b) = (a.unwrap_or(&empty), b.unwrap_or(&empty));
    let mut names: Vec<&String> = a.keys().chain(b.keys()).collect();
    names.sort();
    names.dedup();
    for n in names {
        value(out, &join(at, n), &join(key, n), a.get(n), b.get(n));
    }
}

/// The tables of a list of tables, else `None`.
fn tables(v: &toml::Value) -> Option<Vec<&toml::Table>> {
    match v {
        toml::Value::Array(a) => a.iter().map(toml::Value::as_table).collect(),
        _ => None,
    }
}

fn value(
    out: &mut Vec<KeyChange>,
    at: &str,
    key: &str,
    a: Option<&toml::Value>,
    b: Option<&toml::Value>,
) {
    if a == b {
        return;
    }
    match (a, b) {
        (Some(toml::Value::Table(x)), Some(toml::Value::Table(y))) => {
            table(out, at, key, Some(x), Some(y))
        }
        (Some(toml::Value::Table(x)), None) => table(out, at, key, Some(x), None),
        (None, Some(toml::Value::Table(y))) => table(out, at, key, None, Some(y)),
        _ => {
            let (ta, tb) = (a.and_then(tables), b.and_then(tables));
            // (a list of tables, an empty list among them: `program = []` after its last
            // program was taken off; but a list that is empty on both sides, or absent on one,
            // is a value: `ladder = []`)
            let is_list =
                |t: &Option<Vec<&toml::Table>>, v: Option<&toml::Value>| t.is_some() || v.is_none();
            let some = ta.as_ref().is_some_and(|t| !t.is_empty())
                || tb.as_ref().is_some_and(|t| !t.is_empty());
            if some && is_list(&ta, a) && is_list(&tb, b) {
                list(out, at, key, ta.unwrap_or_default(), tb.unwrap_or_default());
            } else {
                push(out, at.to_owned(), key.to_owned(), change_of(a, b));
            }
        }
    }
}

fn list(out: &mut Vec<KeyChange>, at: &str, key: &str, a: Vec<&toml::Table>, b: Vec<&toml::Table>) {
    let id = |t: &toml::Table| match t.get("id")? {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(i) => Some(i.to_string()),
        _ => None,
    };
    let by_id = a.iter().chain(&b).all(|t| id(t).is_some());
    let ekey = format!("{key}[]");
    if by_id {
        let mut ids: Vec<String> = a.iter().chain(&b).filter_map(|t| id(t)).collect();
        ids.sort();
        ids.dedup();
        for i in ids {
            let x = a.iter().find(|t| id(t).as_deref() == Some(&i));
            let y = b.iter().find(|t| id(t).as_deref() == Some(&i));
            let eat = format!("{at}[{i}]");
            match (x, y) {
                (Some(x), Some(y)) => table(out, &eat, &ekey, Some(x), Some(y)),
                _ => push(out, eat, ekey.clone(), change_of(x, y)),
            }
        }
    } else {
        // (by place, from 1, as the control API's paths count them)
        for k in 0..a.len().max(b.len()) {
            let eat = format!("{at}[{}]", k + 1);
            match (a.get(k), b.get(k)) {
                (Some(x), Some(y)) => table(out, &eat, &ekey, Some(x), Some(y)),
                (x, y) => push(out, eat, ekey.clone(), change_of(x, y)),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;

    fn keys(a: &str, b: &str) -> Vec<(String, String, &'static str)> {
        changed_keys(&toml::from_str(a).unwrap(), &toml::from_str(b).unwrap())
            .into_iter()
            .map(|c| (c.at, c.key, c.effect.name()))
            .collect()
    }

    /// Programs are matched by id whatever their place; a value changed, one added and one
    /// taken out are each one key; a program added is one change; an audio track's label is
    /// a table change, its layout a restart.
    #[test]
    fn the_keys_two_files_differ_in() {
        let a = r#"
            [[carrier]]
            id = 1
            [[carrier.program]]
            id = "a"
            video = { max_kbps = 4000, weight = 1.0 }
            audio = [ { language = "eng", label = "x" } ]
            [[carrier.program]]
            id = "b"
        "#;
        let b = r#"
            [[carrier]]
            id = 1
            [[carrier.program]]
            id = "c"
            [[carrier.program]]
            id = "b"
            [[carrier.program]]
            id = "a"
            video = { max_kbps = 5000, min_kbps = 1000 }
            audio = [ { language = "eng", label = "y", layout = "5.1" } ]
        "#;
        let got = keys(a, b);
        let want = [
            (
                "carrier[1].program[a].audio[1].label",
                "carrier[].program[].audio[].label",
                "tables",
            ),
            (
                "carrier[1].program[a].audio[1].layout",
                "carrier[].program[].audio[].layout",
                "track",
            ),
            (
                "carrier[1].program[a].video.max_kbps",
                "carrier[].program[].video.max_kbps",
                "switch",
            ),
            (
                "carrier[1].program[a].video.min_kbps",
                "carrier[].program[].video.min_kbps",
                "in place",
            ),
            (
                "carrier[1].program[a].video.weight",
                "carrier[].program[].video.weight",
                "in place",
            ),
            ("carrier[1].program[c]", "carrier[].program[]", "member"),
        ];
        let want: Vec<(String, String, &str)> = want
            .iter()
            .map(|(a, k, e)| ((*a).to_owned(), (*k).to_owned(), *e))
            .collect();
        assert_eq!(got, want);
        assert!(keys(a, a).is_empty());
    }

    /// SPEC §13.4 (what viewers see of a change) and §13.5.2 (a program's own value, else its
    /// carrier's, else the defaults'): a carrier's or the defaults' value that no program
    /// takes changes nothing on air, and the report says so; one that a program takes, in the
    /// old file or the new one, says what that program does. The owner's review, 2026-12-08:
    /// carrier 1's format, both of whose programs set their own, read "that program freezes
    /// or goes black for about 1 s".
    #[test]
    fn a_value_no_program_takes_does_nothing_on_air() {
        let impacts = |a: &str, b: &str| -> Vec<(String, &'static str)> {
            changed_keys(&toml::from_str(a).unwrap(), &toml::from_str(b).unwrap())
                .iter()
                .map(|c| (c.at.clone(), c.impact()))
                .collect()
        };
        let carriers = |fmt: &str, b_video: &str, two: &str| {
            format!(
                "[[carrier]]\nid = 1\nvideo = {{ format = \"{fmt}\" }}\n\
                 [[carrier.program]]\nid = \"a\"\nvideo = {{ format = \"480i\" }}\n\
                 [[carrier.program]]\nid = \"b\"\n{b_video}\n\
                 [[carrier]]\nid = 2\n{two}\n[[carrier.program]]\nid = \"c\"\n"
            )
        };
        let own = "video = { format = \"1080i\", max_kbps = 9000 }";
        let none = "video = { max_kbps = 9000 }";
        let switch = "that program freezes or goes black for about 1 s";
        let untaken = "nothing on air; no program uses this carrier setting now";
        let at = |k: &str, i: &'static str| vec![(k.to_owned(), i)];
        // both programs set their own format: the carrier's is no program's
        assert_eq!(
            impacts(&carriers("480i", own, ""), &carriers("720p", own, "")),
            at("carrier[1].video.format", untaken)
        );
        // program b takes the carrier's: it switches
        assert_eq!(
            impacts(&carriers("480i", none, ""), &carriers("720p", none, "")),
            at("carrier[1].video.format", switch)
        );
        // program b gives up its own format in the same file: it takes the new one
        let got = impacts(&carriers("480i", own, ""), &carriers("720p", none, ""));
        assert!(
            got.contains(&("carrier[1].video.format".to_owned(), switch)),
            "{got:?}"
        );
        // a carrier with no programs
        assert_eq!(
            impacts(
                "[[carrier]]\nid = 3\nstandby_input = \"x\"\n",
                "[[carrier]]\nid = 3\nstandby_input = \"y\"\n"
            ),
            at("carrier[3].standby_input", untaken)
        );
        // the defaults: taken by a program whose carrier sets none (c, on carrier 2), and by
        // no program once carrier 2 sets its own
        let defaults = |fmt: &str, two: &str| {
            format!(
                "[defaults]\nvideo = {{ format = \"{fmt}\" }}\n{}",
                carriers("480i", own, two)
            )
        };
        assert_eq!(
            impacts(&defaults("480i", ""), &defaults("720p", "")),
            at("defaults.video.format", switch)
        );
        let two = "video = { format = \"1080i\" }";
        assert_eq!(
            impacts(&defaults("480i", two), &defaults("720p", two)),
            at(
                "defaults.video.format",
                "nothing on air; no program uses this default now"
            )
        );
        // an audio list is taken whole: a program with tracks of its own takes none of the
        // carrier's
        let audio = |lang: &str| {
            format!(
                "[[carrier]]\nid = 1\naudio = [{{ language = \"{lang}\" }}]\n\
                 [[carrier.program]]\nid = \"a\"\naudio = [{{ language = \"eng\" }}]\n"
            )
        };
        let got = impacts(&audio("eng"), &audio("spa"));
        assert!(
            !got.is_empty() && got.iter().all(|(_, i)| *i == untaken),
            "{got:?}"
        );
    }

    #[test]
    fn folding_and_wildcards() {
        assert_eq!(fold("carrier[].video.max_kbps"), "defaults.video.max_kbps");
        assert_eq!(
            fold("carrier[].program[].audio[].label"),
            "defaults.audio[].label"
        );
        assert_eq!(
            fold("carrier[].program[].short_name"),
            "carrier[].program[].short_name"
        );
        assert_eq!(effect_of("tuning.statmux.alpha"), InPlace);
        assert_eq!(effect_of("tuning.output.pcr_interval_ms"), Carrier);
        assert_eq!(effect_of("output.delay_ms"), TIME_BASE);
        assert_eq!(effect_of("telemetry.resource.x"), Beside);
        assert_eq!(
            effect_of("rating_system[].dimension[].values[].abbrev"),
            Tables
        );
        assert!(matches!(effect_of("nonsense.key"), Restart(_)));
    }
}
