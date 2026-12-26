//! The ways of a service that nobody disturbs, and of one that ends by itself.
use super::home::{Got, Home, IDLE, Lab, error};
use super::proxy::At;
use super::{Scenario, When, scenario};
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::OpenOptionsExt;
use std::time::{Duration, Instant};

pub fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("thin_path", When::Shared, thin_path),
        scenario("hundred_clients", When::Shared, hundred_clients),
        scenario("silent_client", When::Shared, silent_client),
        scenario("client_leaves_a_wake", When::Shared, client_leaves_a_wake),
        scenario("root_contents_stay", When::Shared, root_contents_stay),
        scenario("never_sleeps/killed", When::Shared, comes_back_by_itself),
        scenario("never_sleeps/token_that_was_left", When::Shared, token_that_was_left),
        scenario("exits_at_once/in_a_start", When::Shared, exits_at_once),
        scenario("exits_at_once/in_a_wake", When::Shared, exits_in_a_wake),
        scenario("exits_at_once/on_another_port", When::Shared, |lab| is_never_ready(lab, "serve 81", &[81])),
        scenario("exits_at_once/without_a_port", When::Shared, |lab| is_never_ready(lab, "never", &[])),
    ]
}

/// Registered, started, asleep, woken, stopped.
fn thin_path(lab: &Lab) {
    let home = Home::new(lab, "thin", "serve 80", true);
    home.done("apply");
    home.refused("registered and not started");
    assert_eq!(home.state(), "stopped");
    home.done("start");
    assert_eq!(home.state(), "running");
    let answered = Instant::now();
    assert_eq!(home.get("/").start(), 1);
    home.until("asleep", IDLE + 15, || home.is_asleep());
    assert!(answered.elapsed().as_secs() >= IDLE, "asleep after {:?}", answered.elapsed());
    // Nobody is woken by a look.
    for _ in 0..3 {
        assert_eq!(home.state(), "asleep");
    }
    home.nothing_is_on("after a look at a service that sleeps");
    assert_eq!(home.get("/").start(), 2);
    home.stopped("after vm stop");
    assert_eq!(home.state(), "stopped");
    assert!(home.units().is_empty(), "{:?}", home.units());
    home.done("start");
    assert_eq!(home.get("/").start(), 3);
}

fn hundred_clients(lab: &Lab) {
    let home = Home::new(lab, "hundred", "serve 80", true).started();
    home.sleep_now();
    let clients: Vec<_> = (0..100).map(|_| home.client("/")).collect();
    for client in clients {
        assert_eq!(client.join().unwrap(), Got::Answer(200, "start 2".into()));
    }
}

/// Requirement 4.3: a connection keeps the service awake, also one that says
/// nothing for longer than `idleSeconds`.
fn silent_client(lab: &Lab) {
    let home = Home::new(lab, "silent", "serve 80", true).started();
    let mut client = TcpStream::connect(("127.0.0.1", home.port)).unwrap();
    std::thread::sleep(Duration::from_secs(2 * IDLE));
    assert_eq!((home.state().as_str(), &home.done("status")["openConnections"]), ("running", &json!(1)));
    write!(client, "GET / HTTP/1.1\r\nHost: web\r\n\r\n").unwrap();
    let mut answer = String::new();
    client.read_to_string(&mut answer).unwrap();
    assert!(answer.ends_with("start 1"), "{answer}");
    drop(client);
    home.until("asleep", IDLE + 15, || home.is_asleep());
}

/// Requirement 2.5: the wake goes on, and the service that nobody asks sleeps
/// again after `idleSeconds`.
fn client_leaves_a_wake(lab: &Lab) {
    let home = Home::behind_proxy(lab, "leaves", "serve 80", true).started();
    home.sleep_now();
    let hold = home.proxy().hold(1, At::Request, "");
    let client = TcpStream::connect(("127.0.0.1", home.port)).unwrap();
    hold.reached(|| false).expect("a request of the wake");
    drop(client);
    std::thread::sleep(Duration::from_millis(200));
    drop(hold);
    home.until("running", 60, || home.state() == "running");
    let awake = Instant::now();
    home.until("asleep", IDLE + 15, || home.is_asleep());
    assert!(awake.elapsed().as_secs() >= IDLE - 2, "asleep after {:?}", awake.elapsed());
    assert_eq!(home.done("status")["lastResult"]["result"], "ready");
    assert_eq!(home.get("/").start(), 3);
}

/// What the service writes beside its data, through every kind of end but a new
/// registration.
fn root_contents_stay(lab: &Lab) {
    let home = Home::new(lab, "contents", "serve 80", true).started();
    let container = home.container().id;
    let mut kept = String::new();
    let ends: [(&str, &dyn Fn()); 3] = [
        ("a", &|| home.sleep_now()),
        ("b", &|| {
            home.stopped("after vm stop");
            home.done("start");
        }),
        ("c", &|| home.kill_the_run()),
    ];
    for (word, end) in ends {
        home.get(&format!("/keep/{word}")).start();
        end();
        kept.push_str(word);
        assert_eq!(home.get("/kept"), Got::Answer(200, kept.clone()));
        assert_eq!(home.container().id, container);
    }
}

/// Without `idleSeconds` it starts without a connection, also after a kill.
fn comes_back_by_itself(lab: &Lab) {
    let home = Home::new(lab, "always", "serve 80", false);
    home.done("apply");
    home.done("start");
    home.until("on without a connection", 10, || home.container().state == "running");
    std::thread::sleep(Duration::from_secs(IDLE + 5));
    assert_eq!(home.get("/").start(), 1);
    home.kill_the_run();
    home.until("off", 20, || home.container().state == "exited");
    home.until("on again without a connection", 30, || home.state() == "running");
    assert_eq!(home.get("/").start(), 2);
    home.stopped("after vm stop");
    std::thread::sleep(Duration::from_secs(5));
    home.nothing_is_on("5 s after vm stop");
}

/// What a `vm start` leaves behind that was killed.
#[derive(Clone, Copy, Debug)]
enum Token {
    None,
    Left,
    /// For comparison: one that no run has used.
    Fresh,
}
/// A service that never sleeps ends at each start, until it has to wait 32 s for
/// the next one. Its run is killed then: how many seconds after the last failure
/// the run after that starts it.
fn waits_after_a_kill(lab: &Lab, token: Token) -> u64 {
    let home = Home::new(lab, &format!("token{token:?}").to_lowercase(), "once 80", false).started();
    let write = |number: u64| {
        let start = json!({"schemaVersion": 1, "token": format!("{number:032x}"), "opens": false});
        let path = home.folder().join("service-start.json");
        // Hamn reads no record that others could read.
        let file = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(path);
        file.and_then(|mut file| file.write_all(start.to_string().as_bytes())).expect("write a record");
    };
    if matches!(token, Token::Left) {
        write(1);
    }
    home.kill_the_run();
    let log = || std::fs::read_to_string(home.folder().join("logs/service.log")).expect("a log");
    let count = || log().matches("ends at start").count();
    let outcome = || {
        let record = std::fs::read(home.folder().join("service-result.json")).ok()?;
        serde_json::from_slice::<serde_json::Value>(&record).ok()
    };
    home.until("six failures", 200, || outcome().is_some_and(|outcome| outcome["failures"] == 6));
    let failed = Instant::now();
    if matches!(token, Token::Left) {
        assert_eq!(outcome().unwrap()["token"], format!("{:032x}", 1), "no run has used the token");
    }
    if matches!(token, Token::Fresh) {
        write(2);
    }
    let before = count();
    home.kill_the_run();
    home.until("the next start", 100, || count() > before);
    let waited = failed.elapsed().as_secs();
    home.stopped("after vm stop");
    waited
}
/// A token means one start without the wait after failures, and not one at each
/// run that finds it.
fn token_that_was_left(lab: &Lab) {
    let [none, left, fresh] = std::thread::scope(|scope| {
        [Token::None, Token::Left, Token::Fresh]
            .map(|token| scope.spawn(move || waits_after_a_kill(lab, token)))
            .map(|waited| waited.join().expect("a service"))
    });
    eprintln!("   started after {none} s, {left} s with a token that was left, {fresh} s with a new one");
    assert!(none >= 28 && left >= 28 && fresh + 5 < left, "{none} s, {left} s with a token, {fresh} s with a new one");
}

fn exits_at_once(lab: &Lab) {
    let home = Home::new(lab, "exits", "exit 3", true);
    home.done("apply");
    let error = error(home.vm("start"));
    assert_eq!(error["code"], "operationFailed", "{error}");
    assert_eq!(error["details"]["exitCode"], 3, "{error}");
    let output = error["details"]["output"].as_array().expect("the last lines");
    assert!(output.iter().any(|line| line.as_str().is_some_and(|line| line.contains("ends with 3"))), "{error}");
    home.refused("after a start that failed");
    home.nothing_is_on("after a start that failed");
    let status = home.done("status");
    assert_eq!((&status["state"], &status["lastResult"]["reason"]), (&json!("stopped"), &json!("exited")), "{status}");
}

/// A client is told, the address stays open, and the next one is told again.
fn exits_in_a_wake(lab: &Lab) {
    let home = Home::new(lab, "once", "once 80", true).started();
    home.sleep_now();
    for failures in [1, 2] {
        let got = home.get("/");
        assert!(matches!(got, Got::Answer(503, _)), "{got:?}");
        let status = home.done("status");
        assert_eq!(status["state"], "asleep", "{status}");
        assert_eq!(status["lastResult"]["failures"], failures, "{status}");
        assert_eq!(status["lastResult"]["exitCode"], 4, "{status}");
        home.until("asleep after a wake that failed", 30, || home.is_asleep());
    }
    home.stopped("after vm stop");
}

fn is_never_ready(lab: &Lab, mode: &str, listening: &[u16]) {
    let home = Home::new(lab, "never", mode, true);
    home.done("apply");
    let start = home.begin_vm("start");
    // The time for an answer begins with the service, after all that is
    // prepared for it.
    home.until("on", 60, || home.container().state == "running");
    let began = Instant::now();
    let error = error(start.end());
    assert!((59..75).contains(&began.elapsed().as_secs()), "after {:?}", began.elapsed());
    assert_eq!(error["details"]["waitedForPort"], 80, "{error}");
    assert_eq!(error["details"]["listening"], json!(listening), "{error}");
    home.refused("after a start that failed");
    home.nothing_is_on("after a start that failed");
    assert_eq!(home.done("status")["lastResult"]["reason"], "notReady");
}
