//! The interface to C as Rust sees it: numbers and layouts of both sides, what
//! each accessor gives, and that a secret comes out in one way only.
use super::*;
use std::mem::{offset_of, size_of};

mod corpus;
mod reference;

const FULL: &str = r#"apiVersion: hamn/v1
kind: Service
metadata: {name: web}
spec:
  image:
    profile: default
    build: {context: ., args: {MODE: build-value}, secrets: [TOKEN]}
  command: [run]
  args: [argument-value, ""]
  port: 8080
  listen: "[::1]:18080"
  protocol: http
  cpus: 2
  memoryMiB: 512
  rootGiB: 4
  data: {mountPoint: /data, sizeGiB: 10}
  connects: [db]
  env: {B: environment-value, A: "é"}
  secretEnv: [KEY]
  atLogin: true
"#;

/// The smallest definition, with more settings behind it.
fn small_text(name: &str, more: &str) -> Vec<u8> {
    format!(
        "apiVersion: hamn/v1\nkind: Service\nmetadata: {{name: {name}}}\nspec:\n  \
         image: {{profile: default, reference: nginx}}\n  port: 80\n  cpus: 1\n  \
         memoryMiB: 128\n  rootGiB: 1\n{more}"
    )
    .into_bytes()
}

fn small(name: &str, more: &str) -> Definition {
    Definition::parse(Host::Posix, &small_text(name, more)).unwrap()
}

fn field(key: &str) -> Field {
    Field::named(key).unwrap_or_else(|| panic!("no field {key}"))
}

/// FULL with what vm apply adds before it stores a definition.
fn stored() -> Definition {
    let mut web = Definition::parse(Host::Posix, FULL.as_bytes()).unwrap();
    web.set(field("image.build.context"), "/srv").unwrap();
    web.set(field("image.build.dockerfile"), "/srv/Dockerfile").unwrap();
    web.set(field("stored.imageId"), &format!("sha256:{}", "0a".repeat(32))).unwrap();
    web.set(field("stored.rootDisk"), "root-1.img").unwrap();
    web.set_secret("KEY", "secret-value").unwrap();
    web
}

#[test]
fn every_number_has_the_name_that_c_gives_it() {
    let kinds: [(&str, &[&str], usize); 6] = [
        ("event", EventType::NAMES, EventType::ALL.len()),
        ("action", Action::NAMES, Action::ALL.len()),
        ("listen", Listening::NAMES, Listening::ALL.len()),
        ("result", Outcome::NAMES, Outcome::ALL.len()),
        ("reason", FailureReason::NAMES, FailureReason::ALL.len()),
        ("state", State::NAMES, State::ALL.len()),
    ];
    for (kind, names, count) in kinds {
        assert_eq!(names.len(), count);
        for index in 0..=count {
            assert_eq!(machine_name(kind, index as u32), names.get(index).copied(), "{kind} {index}");
        }
    }
    assert_eq!(machine_name("other", 0), None);
}

#[test]
fn every_struct_has_the_layout_of_c() {
    assert_eq!(
        layout(0),
        [
            size_of::<RawSnapshot>(),
            offset_of!(RawSnapshot, total_memory_mib),
            offset_of!(RawSnapshot, running_memory_mib),
            offset_of!(RawSnapshot, load_1m),
            offset_of!(RawSnapshot, unread),
            offset_of!(RawSnapshot, pressure),
            offset_of!(RawSnapshot, logical_cpus),
            offset_of!(RawSnapshot, power),
            offset_of!(RawSnapshot, battery_percent),
            offset_of!(RawSnapshot, reserved),
        ]
    );
    assert_eq!(
        layout(1),
        [
            size_of::<Limits>(),
            offset_of!(Limits, memory_reserve_mib),
            offset_of!(Limits, max_load_per_cpu),
            offset_of!(Limits, refused_pressure),
            offset_of!(Limits, min_battery_percent),
        ]
    );
    assert_eq!(
        layout(2),
        [
            size_of::<RawSettings>(),
            offset_of!(RawSettings, memory_reserve_mib),
            offset_of!(RawSettings, memory_pressure),
            offset_of!(RawSettings, max_load_per_cpu),
            offset_of!(RawSettings, min_battery_percent),
        ]
    );
    assert_eq!(
        layout(3),
        [
            size_of::<MachineLimits>(),
            offset_of!(MachineLimits, lock_wait_ms),
            offset_of!(MachineLimits, ready_ms),
            offset_of!(MachineLimits, stop_ms),
            offset_of!(MachineLimits, force_stop_ms),
            offset_of!(MachineLimits, hold_ms),
        ]
    );
    assert_eq!(
        layout(4),
        [
            size_of::<RawEvent>(),
            offset_of!(RawEvent, idle_ms),
            offset_of!(RawEvent, failure_age_ms),
            offset_of!(RawEvent, kind),
            offset_of!(RawEvent, failures),
        ]
    );
    assert_eq!(
        layout(5),
        [
            size_of::<RawOutput>(),
            offset_of!(RawOutput, deadline_ms),
            offset_of!(RawOutput, retry_after_ms),
            offset_of!(RawOutput, actions),
            offset_of!(RawOutput, action_count),
            offset_of!(RawOutput, listen),
            offset_of!(RawOutput, deadline_is_awake),
            offset_of!(RawOutput, result),
            offset_of!(RawOutput, reason),
            offset_of!(RawOutput, failures_changed),
            offset_of!(RawOutput, failures),
            offset_of!(RawOutput, state),
            offset_of!(RawOutput, open_connections),
            offset_of!(RawOutput, reserved),
        ]
    );
    assert!(layout(6).is_empty());
}

#[test]
fn a_definition_is_read_setting_by_setting() {
    let web = Definition::parse(Host::Posix, FULL.as_bytes()).unwrap();
    assert_eq!(web.name(), "web");
    assert_eq!(web.number(field("memoryMiB")), Some(512));
    assert_eq!(web.number(field("atLogin")), Some(1));
    assert_eq!(web.number(field("idleSeconds")), None);
    assert_eq!(web.number(field("listen")), None);
    assert_eq!(web.string(field("protocol")), Some("http"));
    assert_eq!(web.string(field("image.build.context")), Some("."));
    assert_eq!(web.string(field("image.reference")), None);
    assert_eq!(web.listen(), Some(Listen { ipv6: true, port: 18080 }));
    let entries = |key| web.entries(field(key)).collect::<Vec<_>>();
    assert_eq!(entries("args"), [(None, "argument-value"), (None, "")]);
    assert_eq!(entries("env"), [(Some("A"), "é"), (Some("B"), "environment-value")]);
    assert_eq!(entries("port"), []);
    assert_eq!(small("db", "").listen(), None);
    assert_eq!(Field::named("image.build.Context"), None);
}

/// C answers for the keys that Rust knows, and not how many there are. Its
/// header says that, and C does not compile when the table has another length.
#[test]
fn the_table_of_settings_ends_where_rust_thinks_it_does() {
    assert_eq!(field("stored.secrets").bit(), 1 << (FIELDS - 1));
    let header = include_str!("../../../host/service/definition.h");
    let sizes: Vec<_> = header.lines().filter_map(|line| line.strip_prefix("#define SERVICE_FIELDS ")).collect();
    assert_eq!(sizes, [FIELDS.to_string()]);
}

#[test]
fn a_secret_comes_out_by_its_name_only() {
    let web = stored();
    assert_eq!(web.secret("KEY").unwrap().expose(), "secret-value");
    assert_eq!(web.secret("OTHER"), None);
    assert_eq!(web.entries(field("stored.secrets")).count(), 0);
    let json = web.json().unwrap();
    let shown = std::str::from_utf8(json.as_bytes()).unwrap();
    let value: serde_json::Value = serde_json::from_str(shown).unwrap();
    assert_eq!(value["name"], "web");
    assert_eq!(value["env"], serde_json::json!(["A", "B"]));
    for hidden in ["secret-value", "environment-value", "argument-value", "root-1.img"] {
        assert!(!shown.contains(hidden), "{hidden}");
    }
    let text = web.text().unwrap();
    assert!(std::str::from_utf8(text.as_bytes()).unwrap().contains("secret-value"));
    assert!(!format!("{:?} {:?}", text, web.secret("KEY")).contains("secret-value"));
}

#[test]
fn what_is_stored_reads_back_as_the_same() {
    let web = stored();
    let text = web.text().unwrap();
    assert_eq!(text.length, text.as_bytes().len());
    let mut again = Definition::parse_stored(Host::Posix, "web", text.as_bytes()).unwrap();
    assert_eq!(web.diff(&again), 0);
    again.set(field("stored.rootDisk"), "root-2.img").unwrap();
    again.set_secret("KEY", "other-value").unwrap();
    assert_eq!(web.diff(&again), field("stored.rootDisk").bit() | field("stored.secrets").bit());
    let changes = web.changes(&again).unwrap();
    assert_eq!(changes.as_bytes(), br#"[{"key":"secretEnv","names":["KEY"]}]"#);
}

#[test]
fn a_refusal_names_the_rule_and_a_failure_its_kind() {
    let refused = |result: Result<Definition, Error>| match result {
        Err(Error::Invalid(reason)) => reason,
        _ => panic!("not refused"),
    };
    let kind = "kind must be Service";
    assert_eq!(refused(Definition::parse(Host::Posix, b"kind: profile\n")), kind);
    for name in ["Profile", "'Profile'"] {
        let answer = Definition::parse(Host::Posix, format!("kind: {name}\n").as_bytes());
        assert_eq!(answer.err(), Some(Error::DockerVm(kind.into())), "{name}");
    }
    assert!(matches!(Definition::parse_stored(Host::Posix, "web", b"kind: Profile\n"), Err(Error::Invalid(_))));
    assert_eq!(refused(Definition::parse_stored(Host::Posix, "a/b", b"")), "invalid profile name");
    // A name that goes on behind a NUL is no name.
    assert_eq!(refused(Definition::parse_stored(Host::Posix, "a\0b", b"")), "invalid profile name");
    let mut web = stored();
    assert_eq!(
        web.set(field("stored.rootDisk"), "data.img"),
        Err(Error::Invalid("stored.rootDisk is not a valid value".into()))
    );
    assert!(matches!(web.set(field("port"), "80"), Err(Error::Invalid(_))));
    assert!(matches!(web.set_secret("KEY", "a\0b"), Err(Error::Invalid(_))));
    assert_eq!(web.secret("KEY").unwrap().expose(), "secret-value");
}

/// A reason goes to a terminal, a log and a result. It may quote a name, but
/// not what stands for a value, wherever the text around it is broken.
#[test]
fn a_reason_quotes_names_and_no_value() {
    const VALUE: &str = "hidden-value";
    let reason = |result: Result<Definition, Error>| match result {
        Ok(_) | Err(Error::NoMemory) => String::new(),
        Err(Error::Invalid(reason) | Error::NotStorable(reason) | Error::DockerVm(reason)) => reason,
    };
    let twice = small_text("web", "  connects: [db, db]\n");
    assert_eq!(reason(Definition::parse(Host::Posix, &twice)), "spec.connects: db is there twice");

    let file = FULL
        .replace("build-value", VALUE)
        .replace("argument-value", VALUE)
        .replace("[run]", &format!("[run, {VALUE}]"))
        .replace("environment-value", VALUE);
    let config = String::from_utf8(stored().text().unwrap().as_bytes().to_vec())
        .unwrap()
        .replace("build-value", VALUE)
        .replace("argument-value", VALUE)
        .replace("environment-value", VALUE)
        .replace("secret-value", VALUE);
    assert_eq!((file.matches(VALUE).count(), config.matches(VALUE).count()), (4, 4));
    let mut refused = 0;
    for (form, text) in [(corpus::Form::File, file), (corpus::Form::Stored, config)] {
        for at in 0..=text.len() {
            if !text.is_char_boundary(at) {
                continue;
            }
            let (before, after) = text.split_at(at);
            for piece in ["", "\n", "\n  ", ": ", "- ", "\"", "'", "[", "]", "{", "}", "#", "&", "*", "!", "\0"] {
                for cut in [0, 1, 8] {
                    let Some(rest) = after.get(cut..) else { continue };
                    let text = [before, piece, rest].concat();
                    let reason = reason(reference::read(Host::Posix, form, text.as_bytes()));
                    refused += usize::from(!reason.is_empty());
                    assert!(!reason.contains(VALUE), "{reason}\n{text}");
                }
            }
        }
    }
    assert!(refused > 10_000, "{refused}");
}

#[test]
fn settings_that_fit_one_by_one_can_be_too_much_together() {
    let variables: String = (0..4).map(|index| format!("    V{index}: \"{}\"\n", "a".repeat(16300))).collect();
    let mut large = small("large", &format!("  env:\n{variables}  secretEnv: [KEY]\n"));
    large.set(field("stored.imageId"), &format!("sha256:{}", "00".repeat(32))).unwrap();
    large.set(field("stored.rootDisk"), "root-1.img").unwrap();
    large.set_secret("KEY", "s").unwrap();
    assert!(large.text().is_ok());
    large.set_secret("KEY", &"s".repeat(16384)).unwrap();
    assert!(matches!(large.text(), Err(Error::NotStorable(reason)) if reason.contains(&TEXT_CAP.to_string())));
}

#[test]
fn a_set_answers_and_keeps_what_it_was_given() {
    let mut set = Set::new().unwrap();
    set.add(small("db", "")).unwrap();
    set.add(small("queue", "  connects: [db]\n")).unwrap();
    set.add_deleted("old").unwrap();
    assert_eq!(set.add(small("db", "")), Err(Error::Invalid(String::new())));
    assert_eq!(set.check(&small("web", "  connects: [queue]\n")), Ok(()));
    set.add(small("web", "  connects: [queue]\n")).unwrap();
    assert_eq!(set.targets("web").unwrap(), ["db", "queue"]);
    assert_eq!(set.users("db").unwrap(), ["queue"]);
    assert_eq!(set.users("web").unwrap(), [""; 0]);
    let Err(Error::Invalid(reason)) = set.check(&small("db", "  connects: [web]\n")) else { panic!("a cycle") };
    assert_eq!(reason, "connects makes a cycle: db -> web -> queue -> db");
    set.add_unreadable("torn", "a line\nand another").unwrap();
    assert!(matches!(set.users("db"), Err(Error::Invalid(reason)) if reason.contains("a line?and another")));
}

/// Each value of a snapshot decides, and each missing one is seen: a wrong bit
/// or number between Rust and C would admit or refuse here.
#[test]
fn admission_refuses_for_what_was_measured_and_for_what_was_not() {
    let settings = Settings {
        memory_reserve_mib: Some(c"1024"),
        memory_pressure: Some(c"warn"),
        max_load_per_cpu: Some(c"1.5"),
        min_battery_percent: Some(c"20"),
    };
    let limits = Limits::parse(settings).unwrap();
    let calm = Snapshot {
        pressure: Some(Pressure::Normal),
        total_memory_mib: Some(16384),
        running_memory_mib: Some(4096),
        load: Some(12.0),
        logical_cpus: Some(8),
        power: Some(Power::Battery),
        battery: Some(Battery::Percent(20)),
    };
    let refusals = |host: Snapshot| limits.refusals(&host, 11264);
    assert_eq!(refusals(calm), [""; 0]);
    assert_eq!(limits.refusals(&calm, 11265), ["memory"]);
    for pressure in [Pressure::Warn, Pressure::Critical] {
        assert_eq!(refusals(Snapshot { pressure: Some(pressure), ..calm }), ["memoryPressure"]);
    }
    assert_eq!(refusals(Snapshot { load: Some(12.1), ..calm }), ["load"]);
    let low = Snapshot { battery: Some(Battery::Percent(19)), ..calm };
    assert_eq!(refusals(low), ["battery"]);
    assert_eq!(refusals(Snapshot { battery: Some(Battery::Missing), ..calm }), ["battery"]);
    for power in [Power::Ac, Power::Ups] {
        assert_eq!(refusals(Snapshot { power: Some(power), ..low }), [""; 0]);
    }
    let busy = Snapshot { load: Some(99.0), pressure: Some(Pressure::Critical), ..low };
    assert_eq!(limits.refusals(&busy, u32::MAX), ["memoryPressure", "memory", "load", "battery"]);
    for unread in [
        Snapshot { pressure: None, ..calm },
        Snapshot { total_memory_mib: None, ..calm },
        Snapshot { running_memory_mib: None, ..calm },
        Snapshot { load: None, ..calm },
        Snapshot { logical_cpus: None, ..calm },
        Snapshot { power: None, ..calm },
        Snapshot { battery: None, ..calm },
    ] {
        assert_eq!(refusals(unread), ["measurementFailed"], "{unread:?}");
    }
    // No sum of memory is so large that it wraps to one that fits.
    for running in [15361, u64::MAX - 11263, u64::MAX] {
        let full = Snapshot { running_memory_mib: Some(running), ..calm };
        assert_eq!(refusals(full), ["memory"], "{running}");
    }
    // Windows gives 255 for a charge that it does not know.
    for percent in [101, u8::MAX] {
        let unknown = Snapshot { battery: Some(Battery::Percent(percent)), ..calm };
        assert_eq!(refusals(unknown), ["measurementFailed"], "{percent}");
        assert_eq!(refusals(Snapshot { power: Some(Power::Ac), ..unknown }), [""; 0]);
    }
    // By default only the memory and its pressure count.
    let default = Limits::parse(Settings::default()).unwrap();
    let little = Snapshot { load: None, logical_cpus: None, power: None, battery: None, ..calm };
    assert_eq!(default.refusals(&little, 12288), [""; 0]);
    let wrong = Settings { max_load_per_cpu: Some(c"fast"), ..Settings::default() };
    assert!(matches!(Limits::parse(wrong), Err(Error::Invalid(reason)) if reason.contains("MAX_LOAD_PER_CPU")));
}

#[test]
fn the_machine_answers_in_the_words_of_machine_h() {
    let mut machine = Machine::new(None).unwrap();
    let at = |elapsed_ms, awake_ms| Time { elapsed_ms, awake_ms };
    let output = machine.step(EventType::Start.into(), at(1000, 500));
    assert_eq!(output.actions, [Action::AcquireLock]);
    assert_eq!((output.state, output.listen), (State::Locking, Listening::Leave));
    assert_eq!(output.deadline, Some(Deadline::Awake(30_500)));
    let locked = Event { kind: EventType::Locked, idle_ms: 0, failures: 0, failure_age_ms: 0 };
    assert_eq!(machine.step(locked, at(1001, 501)).actions, [Action::Prepare]);
    let failed = machine.step(EventType::StepFailed.into(), at(1002, 502));
    assert_eq!((failed.outcome, failed.reason), (Outcome::Failed, FailureReason::Prepare));
    assert_eq!(failed.failures, Some(1));
    assert_eq!(failed.retry_after_ms, 1000);
    assert_eq!(failed.actions, [Action::Record, Action::ReleaseLock, Action::FailWaiting]);
}

/// A handle can move to another thread, and a text with it.
#[test]
fn handles_are_send() {
    fn is_send<T: Send>(value: T) -> T {
        value
    }
    let web = is_send(stored());
    let text = std::thread::spawn(move || web.text().unwrap()).join().unwrap();
    assert!(text.as_bytes().starts_with(b"kind: Service\n"));
    drop(is_send(Set::new().unwrap()));
    drop(is_send(Machine::new(None).unwrap()));
}

/// Two readers of one format disagree sooner or later: C reads definitions, and
/// the YAML crate of Rust reads kubeconfig files alone. The sources are the same
/// everywhere and may be missing where the test runs, so macOS looks at them.
#[cfg(target_os = "macos")]
#[test]
fn no_rust_reads_the_yaml_of_a_definition() {
    fn visit(directory: &std::path::Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(directory).unwrap().map(|entry| entry.unwrap().path()) {
            if entry.is_dir() {
                visit(&entry, found);
            } else if std::fs::read_to_string(&entry).is_ok_and(|text| text.contains(concat!("serde", "_yaml"))) {
                found.push(entry.file_name().unwrap().to_string_lossy().into_owned());
            }
        }
    }
    let mut found = Vec::new();
    visit(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("control"), &mut found);
    assert_eq!(found, ["kubernetes.rs"]);
}

#[test]
fn windows_has_its_own_names_and_paths() {
    let named = |host, name: &str| {
        let text = String::from_utf8(small_text("a", "")).unwrap().replace("default", name);
        Definition::parse(host, text.as_bytes()).is_ok()
    };
    for (name, posix, windows) in [
        ("default", true, true),
        ("Ubuntu-24.04", false, true),
        ("...", false, true),
        (".", false, false),
        ("..", false, false),
        ("cache", false, false),
        ("a b", false, false),
    ] {
        assert_eq!((named(Host::Posix, name), named(Host::Windows, name)), (posix, windows), "{name}");
    }
    // The dot is for image.profile alone.
    assert!(Definition::parse(Host::Windows, &small_text("a.b", "")).is_err());
    assert!(Definition::parse(Host::Windows, &small_text("a", "  connects: [b.c]\n")).is_err());

    let stores = |host, context: &str, dockerfile: &str| {
        let mut web = Definition::parse(host, FULL.as_bytes()).unwrap();
        for (key, text) in [
            ("image.build.context", context),
            ("image.build.dockerfile", dockerfile),
            ("stored.imageId", &format!("sha256:{}", "00".repeat(32))),
            ("stored.rootDisk", "root-1.img"),
        ] {
            web.set(field(key), text).unwrap();
        }
        web.set_secret("KEY", "v").unwrap();
        web.text().is_ok()
    };
    for (path, posix, windows) in [
        ("/srv/web", true, false),
        ("srv", false, false),
        ("C:\\web", false, true),
        ("z:\\", false, true),
        ("C:web", false, false),
        ("C:/web", false, false),
        ("1:\\web", false, false),
        ("\\web", false, false),
        ("\\\\server\\share", false, true),
        ("\\\\server\\share\\web", false, true),
        ("\\\\server", false, false),
        ("\\\\server\\", false, false),
        ("\\\\\\share", false, false),
        ("\\\\?\\C:\\web", false, true),
    ] {
        for (host, accepted, good) in [(Host::Posix, posix, "/ok"), (Host::Windows, windows, "C:\\ok")] {
            assert_eq!(stores(host, path, good), accepted, "context {path} on {host:?}");
            assert_eq!(stores(host, good, path), accepted, "dockerfile {path} on {host:?}");
        }
    }
}

/// Everything but the name in image.profile and the form of the stored paths
/// gets one answer on every system.
#[test]
fn the_rules_of_two_hosts_differ_for_names_and_paths_alone() {
    const PATHS: &str = "image.build must hold two absolute paths";
    let is_profile = |result: &Result<Definition, Error>| {
        matches!(result, Err(Error::Invalid(reason)) if reason.contains("image.profile is not a valid"))
    };
    let is_path =
        |result: &Result<Definition, Error>| matches!(result, Err(Error::Invalid(reason)) if reason == PATHS);
    let (mut profiles, mut paths) = (0, 0);
    let mut compare = |form, text: &[u8]| {
        let (posix, windows) = (reference::read(Host::Posix, form, text), reference::read(Host::Windows, form, text));
        let shown = || String::from_utf8_lossy(text).into_owned();
        match (&posix, &windows) {
            (Ok(left), Ok(right)) => {
                assert_eq!(left.diff(right), 0, "{}", shown());
                assert_eq!(left.json().unwrap().as_bytes(), right.json().unwrap().as_bytes(), "{}", shown());
            }
            (Err(left), Err(right)) if left == right => {}
            _ if is_profile(&posix) => {
                profiles += 1;
                if let Ok(windows) = &windows {
                    assert!(windows.string(field("image.profile")).unwrap().contains('.'), "{}", shown());
                }
            }
            _ => {
                paths += 1;
                assert!(is_path(&posix) != is_path(&windows) && form == corpus::Form::Stored, "{}", shown());
            }
        }
    };
    for case in corpus::cases() {
        compare(case.form, &case.text);
    }
    for block in 0..10 {
        for host in [Host::Posix, Host::Windows] {
            for (form, text) in reference::mutations(host, block) {
                compare(form, &text);
            }
        }
    }
    assert!(profiles > 0 && paths > 0);
}

/// vm schema of Windows and the flag --profile there name the same things.
#[test]
fn the_schema_of_windows_differs_for_image_profile_alone() {
    let value = |host| -> serde_json::Value { serde_json::from_slice(schema(host).unwrap().as_bytes()).unwrap() };
    let (posix, mut windows) = (value(Host::Posix), value(Host::Windows));
    let profile = &mut windows["schema"]["properties"]["spec"]["properties"]["image"]["properties"]["profile"];
    assert_eq!(profile["pattern"], "^[A-Za-z0-9._-]+$");
    assert_eq!(profile["not"], serde_json::json!({"enum": ["cache", ".", ".."]}));
    profile["pattern"] = "^[A-Za-z0-9_-]+$".into();
    profile["not"] = serde_json::json!({"const": "cache"});
    assert_eq!(posix, windows);
}

const REFERENCE: &str = include_str!("reference.txt");

/// The proof that the policy is one and the same on every system. A line that
/// differs names the case; for `mutations N`, `a_block_of_mutations_in_detail`
/// prints each input of block N on both systems.
#[test]
fn the_reference_output_is_the_same() {
    let (expected, output) = (reference::common(REFERENCE), reference::common(&reference::output()));
    if let Some(difference) = reference::first_difference(&expected, &output) {
        panic!("{difference}");
    }
}

/// Only macOS has a VM for each service, and Docker VMs.
#[test]
fn the_texts_name_what_this_system_has() {
    let schema = schema(Host::Posix).unwrap();
    let schema = std::str::from_utf8(schema.as_bytes()).unwrap();
    for word in ["Mac", " VM", " disk"] {
        assert_eq!(schema.contains(word), cfg!(target_os = "macos"), "{word}: {schema}");
    }
    let schema: serde_json::Value = serde_json::from_str(schema).unwrap();
    let example = schema["example"]["definition"].as_str().unwrap();
    Definition::parse(Host::Posix, example.as_bytes()).unwrap();
    // Design 17.8: these make a new container.
    if !cfg!(target_os = "macos") {
        let text = schema["schema"]["properties"]["spec"]["properties"]["rootGiB"]["description"].as_str().unwrap();
        for setting in ["image", "rootGiB", "env", "secretEnv", "command", "args", "connects", "data"] {
            assert!(text.contains(setting), "{setting}: {text}");
        }
        let spec = &schema["schema"]["properties"]["spec"]["properties"];
        let text = spec["image"]["properties"]["reference"]["description"].as_str().unwrap();
        assert!(text.contains("has already") && !text.contains("pulls"), "{text}");
        let text = spec["listen"]["description"].as_str().unwrap();
        assert!(text.contains("on Linux every program of this computer"), "{text}");
    }
}

/// The comparison is only worth something if it sees a single change.
#[test]
fn a_change_of_the_output_is_found() {
    let changed = |from: &str, to: &str| {
        assert!(REFERENCE.contains(from), "{from}");
        reference::first_difference(REFERENCE, &REFERENCE.replacen(from, to, 1)).unwrap()
    };
    assert_eq!(reference::first_difference(REFERENCE, REFERENCE), None);
    let limit = "image.build.context: 1024 letters => invalid";
    assert!(changed(limit, "image.build.context: 1024 letters => ok").contains(limit));
    let block = "mutations 17: ";
    let difference = changed(block, "mutations 17: 1");
    assert!(difference.contains(block) && difference.contains("mutations 16"));
    let short = REFERENCE.trim_end();
    assert!(reference::first_difference(REFERENCE, short).unwrap().contains("(the end)"));
    assert!(reference::first_difference(short, REFERENCE).unwrap().contains("(the end)"));
}

/// Every limit of a text has a case on both sides, so that a limit that another
/// system defines differently cannot pass.
#[test]
fn the_reference_holds_both_sides_of_the_path_limit() {
    for key in ["image.build.context", "image.build.dockerfile"] {
        assert!(REFERENCE.contains(&format!("\n{key}: 1023 letters => ok\n")), "{key}");
        assert!(REFERENCE.contains(&format!("\n{key}: 1024 letters => invalid: ")), "{key}");
    }
    assert!(REFERENCE.contains("\ndata.mountPoint behind a slash: 1022 letters => ok\n"));
    assert!(REFERENCE.contains("\ndata.mountPoint behind a slash: 1023 letters => invalid: "));
}

#[test]
fn every_case_has_a_label_of_its_own() {
    let mut labels = std::collections::HashSet::new();
    for case in corpus::cases() {
        assert!(labels.insert(case.label.clone()), "{}", case.label);
    }
}

/// `HAMN_POLICY_BLOCK=17 cargo test -- --ignored --nocapture in_detail`, with
/// `HAMN_POLICY_HOST=windows` for a line `windows mutations 17`.
#[test]
#[ignore = "prints one block of the mutations"]
fn a_block_of_mutations_in_detail() {
    let block = std::env::var("HAMN_POLICY_BLOCK").expect("HAMN_POLICY_BLOCK").parse().expect("a number");
    let host = match std::env::var("HAMN_POLICY_HOST").as_deref() {
        Ok("windows") => Host::Windows,
        _ => Host::Posix,
    };
    print!("{}", reference::block_in_detail(host, block));
}

/// Only for an intended change of the policy, on macOS; the commit says why the
/// answers change.
#[test]
#[ignore = "writes control/service/policy/reference.txt"]
fn write_the_reference() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("control/service/policy/reference.txt");
    std::fs::write(path, reference::output()).unwrap();
}
