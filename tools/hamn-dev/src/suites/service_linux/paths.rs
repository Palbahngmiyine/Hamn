//! The ways of a service that nobody disturbs, and of one that ends by itself.
use super::home::{Got, Home, IDLE, Lab, error};
use super::{Scenario, When, scenario};
use serde_json::json;
use std::time::{Duration, Instant};

pub fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("thin_path", When::Shared, thin_path),
        scenario("hundred_clients", When::Shared, hundred_clients),
        scenario("root_contents_stay", When::Shared, root_contents_stay),
        scenario("never_sleeps/killed", When::Shared, comes_back_by_itself),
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
