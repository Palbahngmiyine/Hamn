//! Services beside each other: one that connects to another, and two for which
//! the memory of this computer is not enough.
use super::home::{Got, Home, Lab, data, error, free_port, get};
use super::{Scenario, When, scenario};
use serde_json::Value;
use std::fs;
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

pub fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("web_db_at_start", When::Shared, web_db_at_start),
        scenario("web_writes_while_stopping", When::Shared, web_writes_while_stopping),
        scenario("target_that_opens_late", When::Shared, target_that_opens_late),
        scenario("admission_refusal", When::Alone, admission_refusal),
        scenario("admission/another_memory_alone", When::Alone, another_memory_alone),
        scenario("admission/replaces_what_uses_much", When::Alone, |lab| replaced_without_room(lab, true)),
        scenario("admission/replaces_what_uses_little", When::Alone, |lab| replaced_without_room(lab, false)),
        scenario("two_at_once", When::Alone, two_at_once),
    ]
}

/// Both registered: `web`, which ends at once without an answer of `db`, and
/// `db`, which has no address of its own.
fn web_and_db<'a>(lab: &'a Lab, label: &str) -> Home<'a> {
    let home = Home::new(lab, label, "front 80", true);
    home.define("db", "serve 80", true, "");
    home.define("web", "front 80", true, "  connects: [db]\n");
    home.done_of("db", "apply");
    home.done("apply");
    home
}
fn of_db(home: &Home, path: &str) -> String {
    match home.get(&format!("/ask/{path}")) {
        Got::Answer(200, body) => body,
        got => panic!("no answer of db: {got:?}"),
    }
}

fn web_db_at_start(lab: &Lab) {
    let home = web_and_db(lab, "front");
    home.done("start");
    assert_eq!((home.get("/").start(), of_db(&home, "").as_str()), (1, "start 1"));
    // Both are off; the client wakes `web`, which wakes `db`.
    home.sleep_now();
    assert_eq!(home.get("/").start(), 2);
    assert!(of_db(&home, "").starts_with("start "));
    let status = home.done("status");
    assert_eq!((&status["targets"][0]["name"], &status["targets"][0]["state"]), (&"db".into(), &"running".into()));
    home.stopped_with("db", "after vm stop");
}

/// The relay stays until the service has ended, also for a target that sleeps.
fn web_writes_while_stopping(lab: &Lab) {
    let home = web_and_db(lab, "farewell");
    home.done("start");
    home.get("/").start();
    home.done("stop");
    home.done("start");
    // While it is open, `web` does not go to sleep by itself: its last request
    // comes with `vm stop`, when `db` sleeps, and not while `db` is stopped.
    let held = TcpStream::connect(("127.0.0.1", home.port)).expect("the address is open");
    assert_eq!(of_db(&home, "kept"), "bye", "while db runs");
    home.done_of("db", "stop");
    home.done_of("db", "start");
    home.until("db asleep", 40, || home.done_of("db", "status")["state"] == "asleep");
    drop(held);
    home.done("stop");
    home.done("start");
    assert_eq!(of_db(&home, "kept"), "byebye", "while db sleeps");
    home.stopped_with("db", "after vm stop");
}

/// `web` needs 30 s before it asks `db`, and `db` then 45 s before it answers:
/// more than the 60 s in which a service has to be ready, and each of them
/// less. The time that `web` waits for a target that sleeps does not count.
fn target_that_opens_late(lab: &Lab) {
    let home = Home::new(lab, "late", "serve 80", true);
    home.define("db", "serve 80 45", true, "");
    home.define("web", "front 80 30", true, "  connects: [db]\n");
    home.done_of("db", "apply");
    home.done("apply");
    home.done_of("db", "start");
    home.until("db asleep", 40, || home.done_of("db", "status")["state"] == "asleep");
    let began = Instant::now();
    home.done("start");
    let took = began.elapsed();
    eprintln!("   web was ready after {took:?}");
    assert!(took.as_secs() >= 75, "nothing was late: {took:?}");
    assert_eq!((home.get("/").start(), of_db(&home, "").as_str()), (1, "start 2"));
    home.stopped_with("db", "after vm stop");
}

/// A value of /proc/meminfo in MiB.
fn memory(name: &str) -> u64 {
    let table = fs::read_to_string("/proc/meminfo").expect("/proc/meminfo");
    let value: Option<u64> = table.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':')?.split_whitespace().next()?.parse().ok());
    value.unwrap_or_else(|| panic!("no {name}")) / 1024
}
fn takes_mib(home: &Home, name: &str, mib: u64) {
    let path = home.path.join(format!("{name}.yaml"));
    let text = fs::read_to_string(&path).expect("a definition");
    let changed = text.replace("memoryMiB: 128", &format!("memoryMiB: {mib}"));
    assert_ne!(text, changed);
    fs::write(&path, changed).expect("write a definition");
}
/// The service gets this part of the memory of this computer.
pub fn takes(home: &Home, name: &str, part: f64) {
    takes_mib(home, name, (memory("MemTotal") as f64 * part) as u64);
}
fn refusal(home: &Home, name: &str, operation: &str) -> Value {
    let mut error = error(home.begin_vm_of(name, operation).end());
    assert_eq!(error["code"], "admissionRefused", "{error}");
    error["details"].take()
}

/// `memoryMiB` alone was changed: what counts is what the container has, which
/// no label of the container says.
fn another_memory_alone(lab: &Lab) {
    let home = Home::new(lab, "applied", "serve 80", false);
    let large = (memory("MemTotal") as f64 * 0.58) as u64;
    home.define("other", "serve 80", true, "");
    takes_mib(&home, "other", large);
    home.done_of("other", "apply");
    let home = home.started();
    let with = |mib: u64| {
        home.define("web", "serve 80", false, "");
        takes_mib(&home, "web", mib);
    };
    // There is room beside the 128 MiB of before.
    home.done_of("other", "start");
    home.done_of("other", "stop");
    let there = home.container().id;
    with(large);
    data(home.begin_apply(&["--start"]).end());
    assert_eq!(home.container().id, there);
    let details = refusal(&home, "other", "start");
    let running = &details["runningProfiles"];
    assert_eq!((&running[0]["name"], &running[0]["memoryMiB"]), (&"web".into(), &large.into()), "{details}");
    assert_eq!(running.as_array().map(Vec::len), Some(1), "{details}");
    with(130);
    data(home.begin_apply(&["--start"]).end());
    assert_eq!(home.container().id, there);
    home.done_of("other", "start");
    home.stopped_with("other", "after vm stop");
}

/// Less memory is left than `web` may take, and yet there is enough for its next
/// version in place of this one: what this one uses comes back, and what it does
/// not use is its own already. Nothing else fits beside it.
fn replaced_without_room(lab: &Lab, uses_much: bool) {
    let home = Home::new(lab, "room", "serve 80", false);
    let there = memory("MemAvailable");
    // Two of the first kind fit into the computer, so that only what is used
    // stands in the way.
    let size = if uses_much { memory("MemTotal") * 48 / 100 } else { there - 200 };
    home.define("web", "serve 80", false, "  env: {LX_VALUE: one}\n");
    takes_mib(&home, "web", size);
    let beside = if uses_much { size } else { 300 };
    home.define("other", "serve 80", true, "");
    takes_mib(&home, "other", beside);
    home.done_of("other", "apply");
    let home = home.started();
    let used = if uses_much { size - 60 } else { 120 };
    home.get(&format!("/use/{used}")).start();
    // Of the second kind only half of what is used is missing then.
    let ballast = memory("MemAvailable").saturating_sub(size - used / 2);
    let ballast = if uses_much { Vec::new() } else { vec![1_u8; (ballast as usize) << 20] };
    let left = memory("MemAvailable");
    assert!(left < size, "{left} MiB are left, enough for {size}");
    let is_refused = || {
        let details = refusal(&home, "other", "start");
        assert_eq!(details["reasons"], serde_json::json!(["memoryPressure"]), "{details}");
    };
    is_refused();
    let container = home.container().id;
    home.edit("LX_VALUE: one", "LX_VALUE: two");
    eprintln!("   {size} MiB, of which {used} are used, with {left} of {} MiB available", memory("MemTotal"));
    data(home.begin_apply(&["--start"]).end());
    assert_ne!(home.container().id, container);
    assert_eq!(home.get("/env/LX_VALUE"), Got::Answer(200, "two".into()));
    if !uses_much {
        is_refused();
    }
    drop(ballast);
    home.stopped("after vm stop");
}
/// `web` and `other`, of which only one fits, and the port of the second.
fn two_large<'a>(lab: &'a Lab, label: &str) -> (Home<'a>, u16) {
    let home = Home::new(lab, label, "serve 80", true);
    let port = free_port();
    home.define("other", "serve 80", true, &format!("  listen: \"127.0.0.1:{port}\"\n"));
    for name in ["web", "other"] {
        takes(&home, name, 0.58);
        home.done_of(name, "apply");
    }
    (home, port)
}

fn admission_refusal(lab: &Lab) {
    let (home, other) = two_large(lab, "refused");
    home.done("start");
    let error = error(home.begin_vm_of("other", "start").end());
    assert_eq!(error["code"], "admissionRefused", "{error}");
    assert_eq!(error["details"]["runningProfiles"][0]["name"], "web", "{error}");
    assert_eq!(get(other, "/"), Got::Refused, "after a start that was refused");
    assert_eq!(home.get("/").start(), 1, "who runs is not disturbed");
    // Requirement 3.1: one that is new is not registered either.
    home.define("third", "serve 80", true, "");
    takes(&home, "third", 0.58);
    let there = (home.containers(), home.engine.tags(&home.hash().unwrap()));
    let error = super::home::error(home.begin_vm_of("third", "apply --start").end());
    assert_eq!((&error["code"], &error["details"]["stage"]), (&"admissionRefused".into(), &"stop".into()), "{error}");
    assert!(!home.path.join(".hamn/third").exists());
    assert_eq!((home.containers(), home.engine.tags(&home.hash().unwrap())), there);

    home.sleep_now();
    home.done_of("other", "start");
    let got = home.get("/");
    assert!(matches!(&got, Got::Answer(503, _)), "{got:?}");
    let status = home.done("status");
    assert_eq!((&status["state"], &status["lastResult"]["reason"]), (&"asleep".into(), &"admission".into()), "{status}");
    assert_eq!(get(other, "/").start(), 1);
    // `other` goes to sleep by itself, and then there is room.
    home.until("served", 60, || matches!(home.get("/"), Got::Answer(200, _)));
    home.stopped_with("other", "after vm stop");
}

fn two_at_once(lab: &Lab) {
    let (home, other) = two_large(lab, "both");
    for name in ["web", "other"] {
        home.done_of(name, "start");
        home.sleep_now();
    }
    for _ in 0..5 {
        // systemd closes the address of a service at its sixth start within 10 s.
        let next = Instant::now() + Duration::from_millis(2500);
        let clients = [home.port, other].map(|port| thread::spawn(move || get(port, "/")));
        let mut got = clients.map(|client| match client.join().unwrap() {
            Got::Answer(status, _) => status,
            got => panic!("{got:?}"),
        });
        got.sort_unstable();
        assert_eq!(got, [200, 503]);
        home.sleep_now();
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
}
