//! Definitions that are valid, that break one rule each, or that YAML itself
//! refuses: the inputs of the reference (`reference.rs`). They repeat, as data,
//! the cases of tests/host/test_service_definition.c, which judges them, and add
//! what can differ between systems: paths at the limit, line ends, bytes above
//! 0x7f and the names and paths of Windows.

use std::collections::BTreeSet;

/// The two texts that hold a definition.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    /// The file of `vm apply`.
    File,
    /// The config.yaml of the service `web`.
    Stored,
}

pub struct Case {
    /// What is special in this one: unique, and printable in the reference.
    pub label: String,
    pub form: Form,
    pub text: Vec<u8>,
}

/// Every key that a file can have, with what follows it.
const PARTS: [(&str, &str); 15] = [
    (
        "image",
        "\n    profile: default\n    build:\n      context: web\n      dockerfile: Dockerfile.prod\n      \
         args: {MODE: fast}\n      secrets: [npm_auth]",
    ),
    ("command", " [node, server.js]"),
    ("args", " [--flag, \"\"]"),
    ("port", " 8080"),
    ("listen", " 127.0.0.1:18080"),
    ("protocol", " http"),
    ("idleSeconds", " 300"),
    ("cpus", " 2"),
    ("memoryMiB", " 512"),
    ("rootGiB", " 4"),
    ("data", " {mountPoint: /data, sizeGiB: 10}"),
    ("connects", " [db, queue]"),
    ("env", " {LEVEL: info, PORT: 80, EMPTY: \"\"}"),
    ("secretEnv", " [DB_PASSWORD, API_KEY]"),
    ("atLogin", " true"),
];

const HEAD: &str = "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: web}\n";
const SPEC: &str = "spec: {image: {profile: a, reference: b}, port: 1, cpus: 1, memoryMiB: 128, rootGiB: 1}\n";

/// A definition with every key.
pub fn full() -> String {
    compose(&[])
}

pub const SMALL: &str = "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: db}\nspec:\n  \
     image: {profile: default, reference: \"postgres:17\"}\n  port: 5432\n  cpus: 1\n  memoryMiB: 512\n  \
     rootGiB: 2\n  listen: \"[::1]:65535\"\n  protocol: tcp\n";

pub const STORED: &str = "kind: Service\nimage:\n  profile: \"default\"\n  build:\n    context: \"/srv/web\"\n    \
     dockerfile: \"/srv/web/Dockerfile\"\n    args:\n      \"MODE\": \"fast\"\ncommand:\n  - \"node\"\nport: 8080\n\
     listen: \"127.0.0.1:18080\"\nprotocol: http\ncpus: 2\nmemoryMiB: 512\nrootGiB: 4\ndata:\n  \
     mountPoint: \"/data\"\n  sizeGiB: 10\nconnects:\n  - \"db\"\nenv:\n  \"LEVEL\": \"info\"\nsecretEnv:\n  \
     - \"API_KEY\"\natLogin: false\nstored:\n  imageId: \"sha256:\
     00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff\"\n  rootDisk: \"root-0a.img\"\n  \
     secrets:\n    \"API_KEY\": \"v\\u0007\"\n";

/// The full file with the text of some keys replaced, or left out (`None`). A
/// key that it does not have comes at the end.
fn compose(changes: &[(&str, Option<&str>)]) -> String {
    let mut text = String::from("apiVersion: hamn/v1\nkind: Service\nmetadata:\n  name: web\nspec:\n");
    let change = |key: &str| changes.iter().find(|(changed, _)| *changed == key).map(|(_, value)| *value);
    for (key, value) in PARTS {
        if let Some(value) = change(key).unwrap_or(Some(value)) {
            text += &format!("  {key}:{value}\n");
        }
    }
    for (key, value) in changes {
        if let Some(value) = value.filter(|_| PARTS.iter().all(|(known, _)| known != key)) {
            text += &format!("  {key}:{value}\n");
        }
    }
    text
}

struct Corpus(Vec<Case>);

impl Corpus {
    fn add(&mut self, label: impl Into<String>, form: Form, text: impl Into<Vec<u8>>) {
        self.0.push(Case { label: label.into(), form, text: text.into() });
    }

    /// The full file with another text of one key.
    fn with(&mut self, key: &str, value: &str) {
        self.add(format!("{key}:{value}"), Form::File, compose(&[(key, Some(value))]));
    }

    /// The same for a text that is too long for a label.
    fn long(&mut self, label: String, key: &str, value: &str) {
        self.add(label, Form::File, compose(&[(key, Some(value))]));
    }

    /// STORED with `from` replaced.
    fn stored(&mut self, from: &str, to: &str) {
        assert_eq!(STORED.matches(from).count(), 1, "{from}");
        self.add(format!("stored, {from} -> {to}"), Form::Stored, STORED.replace(from, to));
    }
}

/// Every case, in the order of the reference. The first three are the valid
/// documents that the mutations start from.
pub fn cases() -> Vec<Case> {
    let mut corpus = Corpus(Vec::new());
    corpus.add("full", Form::File, full());
    corpus.add("small", Form::File, SMALL);
    corpus.add("stored", Form::Stored, STORED);
    presence(&mut corpus);
    types(&mut corpus);
    limits(&mut corpus);
    names(&mut corpus);
    documents(&mut corpus);
    stored(&mut corpus);
    bytes(&mut corpus);
    corpus.0
}

fn presence(corpus: &mut Corpus) {
    for (key, _) in PARTS {
        corpus.add(format!("without {key}"), Form::File, compose(&[(key, None)]));
    }
    corpus.add("without listen and protocol", Form::File, compose(&[("listen", None), ("protocol", None)]));
    for (key, value) in [
        ("image", " {reference: nginx}"),
        ("image", " {profile: default, build: {dockerfile: x}}"),
        ("image", " {profile: default}"),
        ("image", " {profile: default, reference: x, build: {context: a}}"),
        ("data", " {sizeGiB: 1}"),
        ("data", " {mountPoint: /data}"),
    ] {
        corpus.with(key, value);
    }
}

fn types(corpus: &mut Corpus) {
    for (key, _) in PARTS {
        for value in [" word", " 20", " true", " [word]", " {word: x}", ""] {
            corpus.with(key, value);
        }
    }
    for (key, value) in [
        ("image", " {profile: [a], reference: x}"),
        ("image", " {profile: default, reference: [x]}"),
        ("image", " {profile: default, build: web}"),
        ("image", " {profile: default, build: {context: [a]}}"),
        ("image", " {profile: default, build: {context: a, dockerfile: {}}}"),
        ("image", " {profile: default, build: {context: a, args: [A]}}"),
        ("image", " {profile: default, build: {context: a, args: {A: [b]}}}"),
        ("image", " {profile: default, build: {context: a, secrets: A}}"),
        ("data", " {mountPoint: [/data], sizeGiB: 1}"),
        ("data", " {mountPoint: /data, sizeGiB: x}"),
        ("command", " [[a]]"),
        ("args", " [a, {b: c}]"),
        ("env", " {A: {b: c}}"),
        ("env", " {[a]: b}"),
        ("connects", " [db, [a]]"),
        ("secretEnv", " [{a: b}]"),
        ("port", " \"8080\""),
        ("atLogin", " \"true\""),
        ("atLogin", " yes"),
        ("atLogin", " false"),
        ("cpus", " 2.0"),
        ("cpus", " +2"),
        ("cpus", " 02"),
        ("cpus", " 0x2"),
        ("cpus", " -2"),
        ("cpus", " 18446744073709551618"),
        ("cpus", " 4294967297"),
        ("cpus", " 9999999999"),
        ("cpus", " 10000000000"),
        ("protocol", " HTTP"),
        ("protocol", " udp"),
        ("protocol", " tcp"),
    ] {
        corpus.with(key, value);
    }
}

fn limits(corpus: &mut Corpus) {
    for (key, least, most) in [
        ("port", 1, 65535),
        ("idleSeconds", 10, 31_536_000),
        ("cpus", 1, 256),
        ("memoryMiB", 128, 1_048_576),
        ("rootGiB", 1, 1024),
    ] {
        for number in BTreeSet::from([0, least - 1, least, most, most + 1]) {
            corpus.with(key, &format!(" {number}"));
        }
    }
    for size in [0, 1, 1024, 1025] {
        corpus.with("data", &format!(" {{mountPoint: /data, sizeGiB: {size}}}"));
    }
    let listed = |count: usize| (0..count).map(|index| format!("\n    - n{index}")).collect::<String>();
    for (key, most) in [("command", 256), ("args", 256), ("connects", 32), ("secretEnv", 64)] {
        for count in [most, most + 1] {
            corpus.long(format!("{key}: {count} entries"), key, &listed(count));
        }
    }
    for count in [256, 257] {
        let entries: String = (0..count).map(|index| format!("\n    n{index}: x")).collect();
        corpus.long(format!("env: {count} entries"), "env", &entries);
    }
    for count in [64, 65] {
        let names: Vec<_> = (0..count).map(|index| format!("n{index}")).collect();
        let build = |inner: &str| format!(" {{profile: default, build: {{context: a, {inner}}}}}");
        corpus.long(
            format!("image.build.args: {count} entries"),
            "image",
            &build(&format!("args: {{{}: x}}", names.join(": x, "))),
        );
        corpus.long(
            format!("image.build.secrets: {count} entries"),
            "image",
            &build(&format!("secrets: [{}]", names.join(", "))),
        );
    }
    // The key, what comes before and behind a run of the letter a, and the
    // longest run. Both paths have a slash of their own at the limit of 1,023.
    for (label, key, before, most, after) in [
        ("command[0]", "command", " [\"", 16384, "\"]"),
        ("args[0]", "args", " [\"", 16384, "\"]"),
        ("env.A", "env", " {A: \"", 16384, "\"}"),
        ("a name in env", "env", " {", 128, ": x}"),
        ("secretEnv[0]", "secretEnv", " [", 128, "]"),
        ("connects[0]", "connects", " [", 63, "]"),
        ("image.reference", "image", " {profile: default, reference: ", 512, "}"),
        ("image.profile", "image", " {profile: ", 63, ", reference: x}"),
        ("image.build.context", "image", " {profile: default, build: {context: ", 1023, "}}"),
        (
            "image.build.dockerfile",
            "image",
            " {profile: default, build: {context: a, dockerfile: ",
            1023,
            "}}",
        ),
        ("data.mountPoint behind a slash", "data", " {sizeGiB: 1, mountPoint: /", 1022, "}"),
    ] {
        for length in [0, most, most + 1] {
            corpus.long(format!("{label}: {length} letters"), key, &format!("{before}{}{after}", "a".repeat(length)));
        }
    }
    for length in [65536, 65537] {
        let mut text = compose(&[]);
        text += &format!("#{}\n", "a".repeat(length - text.len() - 2));
        corpus.add(format!("a file of {length} bytes"), Form::File, text);
    }
}

fn names(corpus: &mut Corpus) {
    for address in [
        "127.0.0.1:1", "127.0.0.1:65535", "\"[::1]:8080\"", "0.0.0.0:80", "\"[::]:80\"", "\"*:80\"",
        "localhost:80", "\":80\"", "192.168.0.2:80", "127.0.0.2:80", "127.1:80", "127.0.0.1", "8080",
        "127.0.0.1:0", "127.0.0.1:65536", "127.0.0.1:080", "127.0.0.1:99999", "\"127.0.0.1: 80\"",
        "\"127.0.0.1:80 \"", "\"127.0.0.1:80\\n\"", "\"::1:80\"", "\"[::1%lo0]:80\"",
        "\"[0:0:0:0:0:0:0:1]:80\"", "\"127.0.0.1:80\\0\"",
    ] {
        corpus.with("listen", &format!(" {address}"));
    }
    for connects in [
        "[localhost]", "[LocalHost]", "[ip6-localhost]", "[IP6-Loopback]", "[\"1\"]", "[\"0123\"]", "[\"0x7f\"]",
        "[\"0X\"]", "[web]", "[WEB]", "[db, queue, db]", "[db, DB]", "[\"a.b\"]", "[\"a b\"]", "[\"\"]", "[\"../x\"]",
        "[\"db\\n\"]", "[cache]", "[Cache]", "[0xdb-1, 1a, a1, 0xg, _]", "[]",
    ] {
        corpus.with("connects", &format!(" {connects}"));
    }
    for (key, value) in [
        ("secretEnv", " [DB=x]"),
        ("secretEnv", " [OK, secret-value]"),
        ("secretEnv", " [1A]"),
        ("secretEnv", " [A.B]"),
        ("secretEnv", " [A, B, A]"),
        ("env", " {\"A=b\": x}"),
        ("env", " {\"\": x}"),
        ("env", " {A: x, B: y, A: z}"),
        ("env", " {A: \"x\\0y\"}"),
        ("env", " {discovery.type: single-node, _a-b: x}"),
        ("env", " {API_KEY: x}"),
        ("command", " [\"\", a]"),
        ("image", " {profile: default, build: {context: a, secrets: [tok=x]}}"),
        ("image", " {profile: default, build: {context: a, secrets: [a, a]}}"),
        ("image", " {profile: default, build: {context: a, args: {A-B: x}}}"),
        ("image", " {profile: default, build: {context: \"\"}}"),
        ("image", " {profile: a/b, reference: x}"),
        ("image", " {profile: cache, reference: x}"),
        // Names that only a WSL distribution can have.
        ("image", " {profile: Ubuntu-24.04, reference: x}"),
        ("image", " {profile: \".\", reference: x}"),
        ("image", " {profile: .., reference: x}"),
        ("image", " {profile: ..., reference: x}"),
        ("image", " {profile: \"a\\n\", reference: x}"),
        ("image", " {profile: default, reference: \"localhost:5000/a/b:1.2@sha256:00\"}"),
        ("image", " {profile: default, reference: --privileged}"),
        ("image", " {profile: default, reference: \"a b\"}"),
    ] {
        corpus.with(key, value);
    }
    for mount in [
        "/", "data", "/data/", "/a//b", "/a/../b", "/a/.", "/dev", "/dev/shm", "/proc", "/sys/fs", "\"/a\\nb\"",
        "/devices", "'C:\\data'",
    ] {
        corpus.with("data", &format!(" {{mountPoint: {mount}, sizeGiB: 1}}"));
    }
}

fn documents(corpus: &mut Corpus) {
    for key in [
        "docker", "mounts", "mountHome", "homeReadOnly", "mountInotify", "sshAgent", "provision", "diskGiB",
        "rosetta", "nestedVirtualization",
    ] {
        corpus.with(key, " true");
    }
    for (key, value) in [
        ("stored", " {imageId: x}"),
        ("Port", " 1"),
        ("image.profile", " a"),
        ("? [a]\n  ", " a"),
        ("TOKEN=x", " x"),
        ("TOKEN x", " x"),
        ("image", " {profile: default, TOKEN=x}"),
        ("image", " {profile: default, build: {context: a, TOKEN=x}}"),
        ("data", " {TOKEN=x}"),
        ("data", " {\"\": 1}"),
        ("image", " {profile: default, reference: x, tag: y}"),
        ("data", " {mountPoint: /d, sizeGiB: 1, port: 1}"),
        ("data", " {mountPoint: /d, sizeGiB: 1, sizeGiB: 2}"),
    ] {
        corpus.with(key, value);
    }
    for (key, value) in PARTS {
        corpus.add(format!("{key} twice"), Form::File, format!("{}  {key}:{value}\n", compose(&[])));
    }
    let without = |line: &str| format!("{}{SPEC}", HEAD.replace(line, ""));
    let named = |metadata: &str| format!("apiVersion: hamn/v1\nkind: Service\nmetadata: {metadata}\n{SPEC}");
    for (label, text) in [
        ("short form", format!("{HEAD}{SPEC}")),
        ("the keys in another order", format!("{SPEC}metadata: {{name: web}}\nkind: Service\napiVersion: hamn/v1\n")),
        ("without spec", HEAD.to_owned()),
        ("without apiVersion", without("apiVersion: hamn/v1\n")),
        ("without kind", without("kind: Service\n")),
        ("without metadata", without("metadata: {name: web}\n")),
        ("apiVersion hamn/v2", format!("{}{SPEC}", HEAD.replace("hamn/v1", "hamn/v2"))),
        ("kind Profile", format!("{}{SPEC}", HEAD.replace("Service", "Profile"))),
        ("metadata {}", named("{}")),
        ("metadata web", named("web")),
        ("metadata {name: a/b}", named("{name: a/b}")),
        ("metadata {name: a.b}", named("{name: a.b}")),
        ("metadata {name: cache}", named("{name: cache}")),
        ("metadata {name: [a]}", named("{name: [a]}")),
        ("metadata {name: a, name: b}", named("{name: a, name: b}")),
        ("metadata {name: a, labels: {}}", named("{name: a, labels: {}}")),
        ("a name of 63 letters", named(&format!("{{name: {}}}", "n".repeat(63)))),
        ("a name of 64 letters", named(&format!("{{name: {}}}", "n".repeat(64)))),
        ("kind twice", format!("{HEAD}{SPEC}kind: Service\n")),
        ("spec twice", format!("{HEAD}{SPEC}{SPEC}")),
        ("a fifth key", format!("{HEAD}{SPEC}status: {{}}\n")),
        ("spec is a list", format!("{HEAD}spec: []\n")),
        ("two documents", format!("{HEAD}{SPEC}---\n{HEAD}{SPEC}")),
        ("nothing", String::new()),
        ("a list", "[kind, Service]\n".into()),
        ("an anchor", "kind: Service\nspec: &a {}\n".into()),
        ("an alias", "kind: Service\nspec: *a\n".into()),
        ("a tag", "kind: Service\nspec: !!map {}\n".into()),
        ("a tag directive", "%TAG ! tag:x,2000:\n---\nkind: Service\n".into()),
        ("20 lists in each other", format!("kind: Service\nspec: {}a{}\n", "[".repeat(20), "]".repeat(20))),
        ("an open mapping", "kind: Service\nspec: {a\n".into()),
        ("a NUL behind the document", format!("{HEAD}{SPEC}\0: x\n")),
    ] {
        corpus.add(label, Form::File, text);
    }
}

fn stored(corpus: &mut Corpus) {
    for (from, to) in [
        // The settings that Hamn adds.
        ("root-0a.img", "root-a/../../x.img"),
        ("root-0a.img", "root-.img"),
        ("root-0a.img", "data.img"),
        ("root-0a.img", "root-a.img.x"),
        ("root-0a.img", "root-a.img\\n"),
        ("\"root-0a.img\"", "\"\""),
        ("  rootDisk: \"root-0a.img\"\n", ""),
        ("aabbccddeeff\"", "aabbccddeefF\""),
        ("aabbccddeeff\"", "aabbccddeef\""),
        ("aabbccddeeff\"", "aabbccddeeff0\""),
        ("\"API_KEY\": ", "\"OTHER\": "),
        ("    \"API_KEY\": ", "    \"OTHER\": x\n    \"API_KEY\": "),
        ("  secrets:\n    \"API_KEY\": \"v\\u0007\"\n", ""),
        ("secretEnv:\n  - \"API_KEY\"\n", ""),
        // The two paths, in the forms of both kinds of system.
        ("\"/srv/web\"", "srv"),
        ("\"/srv/web/Dockerfile\"", "Dockerfile"),
        ("    dockerfile: \"/srv/web/Dockerfile\"\n", ""),
        ("\"/srv/web\"", "'C:\\srv\\web'"),
        ("\"/srv/web/Dockerfile\"", "'C:\\srv\\web\\Dockerfile'"),
        ("\"/srv/web\"", "'\\\\server\\share\\web'"),
        ("profile: \"default\"", "profile: \"Ubuntu-24.04\""),
        ("kind: Service\n", ""),
        ("kind: Service\n", "kind: Service\nkind: Service\n"),
        ("kind: Service\n", "kind: Service\napiVersion: hamn/v1\n"),
        ("kind: Service\n", "kind: Service\nTOKEN=x: y\n"),
        ("kind: Service\n", "kind: Service\ndocker: {}\n"),
        ("stored:\n", "stored:\n  TOKEN=x: y\n"),
        ("port: 8080\n", ""),
        ("port: 8080\n", "port: 65536\n"),
    ] {
        corpus.stored(from, to);
    }
    let (before, _) = STORED.split_once("stored:\n").unwrap();
    corpus.add("stored, without stored", Form::Stored, before);
    corpus.add("stored, both paths of Windows", Form::Stored, windows_paths(STORED));
    for length in [1, 64, 65] {
        let name = format!("root-{}.img", "a".repeat(length));
        corpus.add(
            format!("stored, a root disk of {length} letters"),
            Form::Stored,
            STORED.replace("root-0a.img", &name),
        );
    }
}

/// STORED or a mutation of it, with the paths of a Windows drive.
pub fn windows_paths(stored: &str) -> String {
    stored
        .replace("\"/srv/web/Dockerfile\"", "'C:\\srv\\web\\Dockerfile'")
        .replace("\"/srv/web\"", "'C:\\srv\\web'")
}

/// What YAML treats in its own way, and what a signed `char` or another end of
/// line could change.
fn bytes(corpus: &mut Corpus) {
    for value in [
        "a: b", "#x", "'", "\\\"", "\\\\", " lead and trail ", "\\n", "\\r\\n", "\\t", "- a", "{}", "~", "null", "%x",
        "\\x01\\x1f\\x7f", "\\x85", "\\xa0", "\\u2028\\u2029", "\\ufeff", "\\ufffe", "\\ufffd", "\u{d55c}\u{ae00}",
        "\u{1f680}", "\\U0010ffff", "\\ud800", "\\U00110000", "$(x)", "*a", "&a", "!!int 3",
    ] {
        corpus.add(
            format!("a value {}", ascii(value)),
            Form::File,
            compose(&[("env", Some(&format!(" {{V: \"{value}\"}}")))]),
        );
    }
    let text = compose(&[]);
    let (before, after) = text.split_once("info").unwrap();
    let raw = |bytes: &[u8]| [before.as_bytes(), bytes, after.as_bytes()].concat();
    for bytes in [
        &b"\xff"[..], b"a\xe2\x80", b"\xc0\xaf", b"\xed\xa0\x80", b"\xf4\x90\x80\x80", b"\x80", b"\x7f", b"\x01",
        b"\x85", b"\xc2\x85", b"\xc3\xa9", b"\xe2\x80\xa8", b"\xef\xbb\xbf", b"\xef\xbf\xbe",
    ] {
        corpus.add(format!("the raw bytes {}", bytes.escape_ascii()), Form::File, raw(bytes));
    }
    corpus.add("line ends of Windows", Form::File, text.replace('\n', "\r\n"));
    corpus.add("line ends of an old Mac", Form::File, text.replace('\n', "\r"));
    corpus.add("stored, line ends of Windows", Form::Stored, STORED.replace('\n', "\r\n"));
    corpus.add("a byte order mark", Form::File, format!("\u{feff}{text}"));
    let utf16 = |mark: [u8; 2], unit: fn(u16) -> [u8; 2]| {
        let mut bytes = mark.to_vec();
        bytes.extend(text.encode_utf16().flat_map(unit));
        bytes
    };
    corpus.add("UTF-16, little end first", Form::File, utf16([0xff, 0xfe], u16::to_le_bytes));
    corpus.add("UTF-16, big end first", Form::File, utf16([0xfe, 0xff], u16::to_be_bytes));
    corpus.add("tabs", Form::File, text.replace("  ", "\t"));
}

fn ascii(text: &str) -> String {
    text.chars()
        .map(|letter| if letter.is_ascii() { letter.to_string() } else { letter.escape_unicode().to_string() })
        .collect()
}
