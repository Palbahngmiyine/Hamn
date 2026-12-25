//! Services beside each other: one that connects to another, and two for which
//! the memory of this computer is not enough.
use super::home::{Got, Home, Lab, error, free_port, get};
use super::{Scenario, When, scenario};
use std::fs;
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

pub fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("web_db_at_start", When::Shared, web_db_at_start),
        scenario("web_writes_while_stopping", When::Shared, web_writes_while_stopping),
        scenario("admission_refusal", When::Alone, admission_refusal),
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

/// The service gets this part of the memory of this computer.
pub fn takes(home: &Home, name: &str, part: f64) {
    let table = fs::read_to_string("/proc/meminfo").expect("/proc/meminfo");
    let kib: f64 = table.split_whitespace().nth(1).and_then(|number| number.parse().ok()).expect("MemTotal");
    let path = home.path.join(format!("{name}.yaml"));
    let text = fs::read_to_string(&path).expect("a definition");
    let changed = text.replace("memoryMiB: 128", &format!("memoryMiB: {}", (kib / 1024.0 * part) as u64));
    assert_ne!(text, changed);
    fs::write(&path, changed).expect("write a definition");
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
