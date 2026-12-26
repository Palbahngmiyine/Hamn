//! What the policy code answers, as one text that must be the same on every
//! system: `reference.txt` was written on macOS by the parser as it was before
//! it was split into files that Linux and Windows compile too.
//!
//! It has a line for each case of the corpus, digests of many random inputs,
//! and the schema, all under the rules of POSIX, and at the end what differs
//! under those of Windows. Out of memory is left out, since its reason is the text of
//! the C library, and so is all that depends on files, an engine or names that
//! exist: the engine and its architecture, systemd, WSL distributions, whether a
//! context exists, HOME, and the length of socket paths. The few words that name
//! a VM or a Mac are others elsewhere: `as_on_macos` and `common`.
use super::super::*;
use super::corpus::{self, Case, Form};
use sha2::{Digest, Sha256};
use std::fmt::Write;

/// Inputs in one block. A digest of a block that differs says where to look.
const BLOCK: usize = 1000;
const BLOCKS: u32 = 200;
const WINDOWS_BLOCKS: u32 = 20;
/// A text up to this long is written out, a longer one as its digest.
const SHOWN: usize = 160;

/// Printable ASCII; everything else as `\xNN`.
fn printable(bytes: &[u8]) -> String {
    let mut text = String::new();
    for byte in bytes {
        match byte {
            b'\\' => text += "\\\\",
            0x20..=0x7e => text.push(char::from(*byte)),
            _ => write!(text, "\\x{byte:02x}").unwrap(),
        }
    }
    text
}

fn hex(digest: Sha256) -> String {
    digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn brief(bytes: &[u8]) -> String {
    let text = printable(bytes);
    if text.len() <= SHOWN {
        return text;
    }
    let digest = hex(Sha256::new_with_prefix(bytes));
    format!("{}... {} bytes, sha256 {}", &text[..40], bytes.len(), &digest[..16])
}

/// The verdict and its reason. The number of errno and the reason of ENOMEM
/// belong to the C library, so neither is here.
fn verdict<T>(result: &Result<T, Error>) -> String {
    match result {
        Ok(_) => "ok".into(),
        Err(Error::Invalid(reason) | Error::DockerVm(reason)) => format!("invalid: {}", as_on_macos(&reason.to_string())),
        Err(Error::NotStorable(reason)) => format!("not storable: {}", as_on_macos(&reason.to_string())),
        Err(Error::NoMemory) => panic!("no memory for this test"),
    }
}

/// The reason with the words that macOS has in it, before a digest is made.
fn as_on_macos(reason: &str) -> String {
    const WORDS: [(&str, &str); 4] = [
        ("always means the VM itself", "always means the container itself"),
        ("only programs on this Mac may", "only programs on this computer may"),
        ("of a Docker VM and cannot", "of a Docker VM of Hamn on macOS and cannot"),
        ("it is that of a Docker VM", "it is not that of a service"),
    ];
    WORDS.iter().fold(reason.to_owned(), |text, (mac, other)| text.replace(other, mac))
}

pub fn read(host: Host, form: Form, text: &[u8]) -> Result<Definition, Error> {
    match form {
        Form::File => Definition::parse(host, text),
        Form::Stored => Definition::parse_stored(host, "web", text),
    }
}

/// Adds what vm apply adds to a file before it stores the definition.
fn complete(definition: &mut Definition, host: Host) {
    let field = |key| Field::named(key).unwrap();
    let (context, dockerfile) = match host {
        Host::Posix => ("/srv/web", "/srv/web/Dockerfile"),
        Host::Windows => ("C:\\srv\\web", "C:\\srv\\web\\Dockerfile"),
    };
    if definition.string(field("image.build.context")).is_some() {
        definition.set(field("image.build.context"), context).unwrap();
        definition.set(field("image.build.dockerfile"), dockerfile).unwrap();
    }
    definition.set(field("stored.imageId"), &format!("sha256:{}", "0123456789abcdef".repeat(4))).unwrap();
    definition.set(field("stored.rootDisk"), "root-7.img").unwrap();
    let names: Vec<_> = definition.entries(field("secretEnv")).map(|(_, name)| name.to_owned()).collect();
    for name in names {
        definition.set_secret(&name, "s\u{e9} \u{7}\"").unwrap();
    }
}

/// Everything that one input gives.
struct Answer {
    verdict: String,
    /// For an accepted input: the verdict on its config.yaml, that text, and
    /// the JSON.
    accepted: Option<(String, Option<Text>, Text)>,
}

fn answer(host: Host, form: Form, text: &[u8]) -> Answer {
    let parsed = read(host, form, text);
    let read = verdict(&parsed);
    let accepted = parsed.ok().map(|mut definition| {
        if form == Form::File {
            complete(&mut definition, host);
        }
        let stored = definition.text();
        let written = verdict(&stored);
        if let Ok(text) = &stored {
            let again = Definition::parse_stored(host, definition.name(), text.as_bytes());
            let again = again.unwrap_or_else(|error| panic!("what is stored must read back: {error:?}"));
            assert_eq!(definition.diff(&again), 0, "what is stored must be the same");
            assert_eq!(again.text().unwrap().as_bytes(), text.as_bytes(), "and be written in one way");
        }
        (written, stored.ok(), definition.json().unwrap())
    });
    Answer { verdict: read, accepted }
}

/// The line of a case, or for one that is shown whole a line for each part.
fn line(case: &Case, answer: &Answer, whole: bool) -> String {
    let show = if whole { printable } else { brief };
    let mut line = format!("{} => {}", printable(case.label.as_bytes()), answer.verdict);
    if let Some((stored, text, json)) = &answer.accepted {
        let text = text.as_ref().map_or(String::new(), |text| show(text.as_bytes()));
        write!(line, "\n    stored: {stored} | {text}\n    json: {}", show(json.as_bytes())).unwrap();
    }
    line + "\n"
}

/// The generator of tests/host/test_service_definition.c, so an input is the
/// same on every system without being stored anywhere.
pub struct Random(u32);

impl Random {
    pub fn new(seed: u32) -> Self {
        assert_ne!(seed, 0);
        Self(seed)
    }

    pub fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 as usize % limit
    }
}

const PIECES: [&[u8]; 40] = [
    b"\n", b"  ", b": ", b"- ", b"[", b"]", b"{", b"}", b"\"", b"'", b"#", b"&a ", b"*a", b"!!str ", b"---\n", b"\t",
    b"\\x00", b"|\n", b">\n", b"? ", b"\xef\xbb\xbf", b"\xff", b"999999999999", b"-1", b"~", b"kind: Service\n",
    b"stored:\n", b"%YAML 1.1\n", b"<<: ", b"localhost", b"0x1", b"cache", b".", b"65536", b"\r\n", b"\xe2\x80\xa8",
    b"/dev/x", b"/../", b"\\", b"C:\\",
];

/// Up to four changes of a valid document, none now and then.
fn mutate(text: &mut Vec<u8>, random: &mut Random) {
    for _ in 0..random.below(5) {
        if text.is_empty() {
            return;
        }
        let at = random.below(text.len());
        let end = (at + 1 + random.below(24)).min(text.len());
        let piece = PIECES[random.below(PIECES.len())];
        match random.below(6) {
            0 => text[at] = random.below(256) as u8,
            1 => text[at] = 0x20 + random.below(0x5f) as u8,
            2 => drop(text.drain(at..end)),
            3 => {
                let part = text[at..end].to_vec();
                text.splice(at..at, part).for_each(drop);
            }
            4 => text.splice(at..at, piece.iter().copied()).for_each(drop),
            _ if random.below(8) == 0 => text.truncate(at),
            _ => {}
        }
    }
}

/// The inputs of one block, from a seed of its own: a block can be repeated
/// alone.
pub fn mutations(host: Host, block: u32) -> impl Iterator<Item = (Form, Vec<u8>)> {
    let stored = match host {
        Host::Posix => corpus::STORED.to_owned(),
        Host::Windows => corpus::windows_paths(corpus::STORED),
    };
    let documents =
        [(Form::File, corpus::full()), (Form::File, corpus::SMALL.to_owned()), (Form::Stored, stored)];
    let mut random = Random::new(block + 1);
    // Neighbouring seeds start alike.
    for _ in 0..16 {
        random.below(2);
    }
    (0..BLOCK).map(move |_| {
        let (form, text) = &documents[random.below(documents.len())];
        let mut text = text.clone().into_bytes();
        mutate(&mut text, &mut random);
        (*form, text)
    })
}

/// All that an answer says, for a digest: each part ends with a NUL, which no
/// part holds.
fn add(digest: &mut Sha256, answer: &Answer) {
    digest.update(&answer.verdict);
    digest.update([0]);
    if let Some((stored, text, json)) = &answer.accepted {
        for part in [stored.as_bytes(), text.as_ref().map_or(&b""[..], Text::as_bytes), json.as_bytes()] {
            digest.update(part);
            digest.update([0]);
        }
    }
}

fn mutation_line(host: Host, block: u32) -> String {
    let (mut sum, mut accepted) = (Sha256::new(), 0);
    for (form, text) in mutations(host, block) {
        let answer = answer(host, form, &text);
        accepted += usize::from(answer.accepted.is_some());
        add(&mut sum, &answer);
    }
    format!("mutations {block}: {accepted} accepted, sha256 {}\n", hex(sum))
}

/// For a block whose digest differs: a line for each input, to compare between
/// two systems.
pub fn block_in_detail(host: Host, block: u32) -> String {
    mutations(host, block)
        .enumerate()
        .map(|(index, (form, text))| {
            let case = Case { label: format!("{block}/{index}"), form, text };
            line(&case, &answer(host, form, &case.text), true)
        })
        .collect()
}

/// A random set of services and the answers about it. Names come from a small
/// pool, so connections meet, miss and make cycles.
fn set_lines(random: &mut Random) -> String {
    const NAMES: [&str; 10] = ["a", "b", "c", "d", "e", "f", "g", "h", "Web", "x-1"];
    const ADDRESSES: [&str; 3] = ["127.0.0.1:80", "127.0.0.1:81", "\"[::1]:80\""];
    let service = |random: &mut Random, name: &str| {
        let mut text = format!(
            "apiVersion: hamn/v1\nkind: Service\nmetadata: {{name: {name}}}\nspec:\n  image: {{profile: default, \
             reference: x}}\n  port: 1\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n"
        );
        if random.below(3) == 0 {
            text += &format!("  listen: {}\n  protocol: tcp\n", ADDRESSES[random.below(3)]);
        }
        if random.below(3) == 0 {
            text += "  atLogin: true\n";
        }
        let targets: Vec<_> =
            NAMES.iter().filter(|target| **target != name && random.below(6) == 0).copied().collect();
        text += &format!("  connects: [{}]\n", targets.join(", "));
        let definition = Definition::parse(Host::Posix, text.as_bytes()).unwrap();
        (format!("{name}->{}", targets.join(",")), definition)
    };
    let mut set = Set::new().unwrap();
    let mut label = Vec::new();
    for name in &NAMES[..random.below(9)] {
        match random.below(24) {
            0 => {
                set.add_unreadable(name, "torn").unwrap();
                label.push(format!("{name} unreadable"));
            }
            1 => {
                set.add_deleted(name).unwrap();
                label.push(format!("{name} deleted"));
            }
            _ => {
                let (text, definition) = service(random, name);
                set.add(definition).unwrap();
                label.push(text);
            }
        }
    }
    let name = NAMES[random.below(NAMES.len())];
    let (candidate, definition) = service(random, name);
    let mut lines = format!("{} + {candidate} => {}\n", label.join(" "), verdict(&set.check(&definition)));
    for (what, names) in [("targets", set.targets(name)), ("users", set.users(name))] {
        let found = names.as_ref().map_or(String::new(), |names| names.join(" "));
        writeln!(lines, "    {what} of {name}: {} | {found}", verdict(&names)).unwrap();
    }
    lines
}

/// One random life of a service, step by step.
fn machine_lines(random: &mut Random) -> String {
    let limits = MachineLimits { lock_wait_ms: 30, ready_ms: 60, stop_ms: 15, force_stop_ms: 5, hold_ms: 10 };
    let mut machine = Machine::new((random.below(2) == 0).then_some(&limits)).unwrap();
    let mut now = Time { elapsed_ms: 1_000, awake_ms: 500 };
    let mut lines = String::new();
    for step in 0..60 {
        let kind = if step == 0 { EventType::Start } else { EventType::ALL[random.below(EventType::ALL.len())] };
        let event = Event {
            kind,
            idle_ms: [0, 40, 10_000][random.below(3)],
            failures: random.below(9) as u32,
            failure_age_ms: random.below(5_000) as i64 - 100,
        };
        let output = machine.step(event, now);
        writeln!(lines, "    {now:?} {event:?} => {output:?}").unwrap();
        // Often right at the deadline, or one beside it.
        let slept = [0, 0, 3, 90_000][random.below(4)];
        let awake = [0, 1, 7, 61_000][random.below(4)];
        now.elapsed_ms += slept + awake;
        now.awake_ms += awake;
        if let Some(Deadline::Awake(at)) = output.deadline.filter(|_| random.below(3) == 0) {
            let ahead = at.saturating_sub(now.awake_ms);
            now.elapsed_ms += ahead;
            now.awake_ms += ahead;
        }
    }
    lines
}

/// The first `shown` of `groups` times `each` texts, and a digest of each group.
fn sampled(what: &str, shown: usize, groups: usize, each: usize, mut next: impl FnMut() -> String) -> String {
    let mut text = String::new();
    for group in 0..groups {
        let mut sum = Sha256::new();
        for index in 0..each {
            let part = next();
            sum.update(&part);
            if group == 0 && index < shown {
                text += &part;
            }
        }
        writeln!(text, "{what} {group}: sha256 {}", hex(sum)).unwrap();
    }
    text
}

pub fn output() -> String {
    let mut text = String::from("# Written by a test: see control/service/policy/tests/reference.rs.\n\n[cases]\n");
    for (index, case) in corpus::cases().iter().enumerate() {
        text += &line(case, &answer(Host::Posix, case.form, &case.text), index < 3);
    }
    text += "\n[mutations]\n";
    for block in 0..BLOCKS {
        text += &mutation_line(Host::Posix, block);
    }
    text += "\n[sets]\n";
    let mut random = Random::new(20_261_223);
    text += &sampled("sets", 20, 20, 100, || set_lines(&mut random));
    text += "\n[machine]\n";
    text += &sampled("machines", 0, 20, 50, || machine_lines(&mut random));
    text += "\n[schema]\n";
    text += &printable(schema(Host::Posix).unwrap().as_bytes());
    text += "\n";
    text + &windows_output()
}

/// The cases with another verdict on Windows, the first one in full, and
/// mutations of definitions as Windows stores them.
fn windows_output() -> String {
    let mut text = String::from("\n[windows]\n");
    for (index, case) in corpus::cases().iter().enumerate() {
        let answer = answer(Host::Windows, case.form, &case.text);
        if index == 0 || answer.verdict != verdict(&read(Host::Posix, case.form, &case.text)) {
            text += &line(case, &answer, index == 0);
        }
    }
    for block in 0..WINDOWS_BLOCKS {
        text += "windows ";
        text += &mutation_line(Host::Windows, block);
    }
    text += &printable(schema(Host::Windows).unwrap().as_bytes());
    text += "\n";
    text
}

/// An output without the texts for users in the schemas, which are others
/// outside of macOS. On macOS all of it.
pub fn common(output: &str) -> String {
    if cfg!(target_os = "macos") {
        return output.into();
    }
    let line = |line: &str| {
        if !line.starts_with("{\"schema\":") {
            return line.to_owned();
        }
        let mut schema = serde_json::from_str(&line.replace("\\\\", "\\")).unwrap();
        leave_texts_out(&mut schema);
        schema.to_string()
    };
    output.split('\n').map(line).collect::<Vec<_>>().join("\n")
}
fn leave_texts_out(schema: &mut serde_json::Value) {
    match schema {
        serde_json::Value::Object(members) => {
            for text in ["description", "definition"] {
                if members.get(text).is_some_and(serde_json::Value::is_string) {
                    members.remove(text);
                }
            }
            members.values_mut().for_each(leave_texts_out);
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(leave_texts_out),
        _ => {}
    }
}

/// Where two outputs part, or None for equal ones.
pub fn first_difference(expected: &str, actual: &str) -> Option<String> {
    let (mut left, mut right) = (expected.split('\n'), actual.split('\n'));
    let mut case = "";
    for number in 1.. {
        match (left.next(), right.next()) {
            (None, None) => break,
            (one, other) if one != other => {
                let shown = |line: Option<&str>| line.unwrap_or("(the end)").to_owned();
                return Some(format!(
                    "line {number}, in \"{case}\"\n  reference: {}\n  now:       {}",
                    shown(one),
                    shown(other)
                ));
            }
            (one, _) => case = one.filter(|line| !line.starts_with(' ')).unwrap_or(case),
        }
    }
    None
}
