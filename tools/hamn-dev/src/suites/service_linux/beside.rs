//! Two commands for one service at the same time: the first one waits at one of its
//! requests to the engine, and the second one comes there.
use super::home::{Home, Lab, data, error};
use super::proxy::At;
use super::replace::{Held, Next, ONE, Point, has, held, is_the_original, record, running, value};
use super::{Scenario, When, scenario};
use serde_json::{Value, json};
use std::fs;

pub fn scenarios() -> Vec<Scenario> {
    let mut all = vec![
        scenario("beside/start_in_a_change", When::Shared, start_in_a_change),
        scenario("beside/change_in_a_start", When::Shared, change_in_a_start),
        scenario("beside/status_in_a_start", When::Shared, status_in_a_start),
        scenario("beside/replacement_in_a_replacement_preparing", When::Shared, both_prepare),
    ];
    type Second = (&'static str, fn(Held));
    let seconds: [Second; 3] = [
        ("start", start_in_a_replacement),
        ("stop", stop_in_a_replacement),
        ("replacement", replacement_in_a_replacement),
    ];
    for (second, body) in seconds {
        for point in [Point::Stopping, Point::Written, Point::Starting] {
            let title = format!("beside/{second}_in_a_replacement_{point:?}").to_lowercase();
            let label = format!("b{second}{}", point as u8);
            all.push(scenario(title, When::Shared, move |lab| body(held(lab, &label, point, Next::Value))));
        }
    }
    all
}

/// A command that changed nothing, since another one is on.
fn conflict(answer: Value, why: &str) {
    let failure = error(answer);
    let message = failure["message"].as_str().expect("a message");
    assert!(failure["code"] == "conflict" && message.contains(why), "{failure}");
}
/// The registered one.
pub fn definition(home: &Home) -> String {
    fs::read_to_string(home.folder().join("config.yaml")).expect("a stored definition")
}
/// The version with this value is the registered one and answers, in the one
/// container that there is, and neither command has left anything. Stops it.
fn is_the_version(home: &Home, wanted: &str) {
    assert_eq!((value(home), home.state()), (has(wanted), "running".to_owned()));
    assert!(definition(home).contains(wanted), "{}", definition(home));
    home.container();
    assert!(!record(home) && home.probes().is_empty(), "{:?}", home.containers());
    assert_eq!(home.networks().len(), 1, "{:?}", home.networks());
    home.stopped("at the end");
}

/// The start is refused at once, and the replacement goes on.
fn start_in_a_replacement(mut held: Held) {
    conflict(held.home.vm("start"), "vm apply --start is replacing this service");
    assert!(!held.apply.is_over(), "{}: it was not held", held.line);
    let (home, there, apply) = held.go_on();
    data(apply.end());
    assert_ne!(home.container().id, there);
    assert_eq!(home.get("/").start(), 1);
    is_the_version(&home, "value-two");
}

/// The stop has the last word: the old version is back in its container, with its
/// contents, and is off.
fn stop_in_a_replacement(held: Held) {
    let stop = held.home.begin_vm("stop");
    let operation = held.home.folder().join("operation.json");
    let is_noted = || fs::read_to_string(&operation).is_ok_and(|text| text.contains("\"vm stop\""));
    held.home.until("noted as a stop", 20, is_noted);
    let (home, there, apply) = held.go_on();
    assert_eq!(data(stop.end())["state"], "stopped");
    let failure = error(apply.end());
    let message = failure["message"].as_str().expect("a message");
    let is_told = message.ends_with("the previous version of service web is back and stopped, as vm stop asked");
    assert!(failure["code"] == "operationFailed" && is_told, "{failure}");
    let details = &failure["details"];
    assert_eq!((&details["rolledBack"], &details["previousRunning"]), (&json!(true), &json!(false)), "{failure}");
    home.refused("after a vm stop during a replacement");
    home.nothing_is_on("after a vm stop during a replacement");
    assert_eq!((home.state(), record(&home), home.container().id), ("stopped".to_owned(), false, there.clone()));
    home.done("start");
    is_the_original(&home, &there);
    is_the_version(&home, "value-one");
}

/// The second one is refused at once, and the version of the first one stays.
fn replacement_in_a_replacement(mut held: Held) {
    held.home.edit("value-two", "value-three");
    conflict(super::replace::replaced(&held.home), "another vm apply --start replaces this service");
    assert!(!held.apply.is_over(), "{}: it was not held", held.line);
    let (home, there, apply) = held.go_on();
    data(apply.end());
    assert_ne!(home.container().id, there);
    is_the_version(&home, "value-two");
}
/// Both have looked at the old version when the first one replaces it.
fn both_prepare(lab: &Lab) {
    let held = held(lab, "bprepare", Point::Preparing, Next::Value);
    held.home.edit("value-two", "value-three");
    let image = held.home.proxy().hold(1, At::Request, "/images/");
    let mut second = held.home.begin_apply(&["--start"]);
    image.reached(|| second.is_over()).expect("the second one asks for its image");
    let (home, there, apply) = held.go_on();
    data(apply.end());
    drop(image);
    conflict(second.end(), "service web was changed by another command in the meantime; nothing was written");
    assert_ne!(home.container().id, there);
    is_the_version(&home, "value-two");
}

/// `vm apply` of a stopped service has its lock, so the start gets the new version,
/// as one after it does.
fn start_in_a_change(lab: &Lab) {
    let home = running(Home::behind_proxy(lab, "bchange", "serve 80", true), "serve 80", ONE);
    let there = home.container().id;
    home.stopped("before the change");
    home.edit("value-one", "value-two");
    let hold = home.proxy().hold(1, At::Answer, "/containers/create");
    let mut apply = home.begin_apply(&[]);
    hold.reached(|| apply.is_over()).expect("a new container");
    let start = home.begin_vm("start");
    drop(hold);
    assert_eq!(data(apply.end())["action"], "configure");
    data(start.end());
    assert_ne!(home.container().id, there);
    assert_eq!(home.get("/").start(), 1);
    is_the_version(&home, "value-two");
}
/// The start has opened the address, so that `vm apply` alone is refused at once.
fn change_in_a_start(lab: &Lab) {
    let home = running(Home::behind_proxy(lab, "bstart", "serve 80", true), "serve 80", ONE);
    let there = home.container().id;
    home.stopped("before the start");
    home.edit("value-one", "value-two");
    let hold = home.proxy().hold(1, At::Request, "/start");
    let mut start = home.begin_vm("start");
    let line = hold.reached(|| start.is_over()).expect("a container starts");
    conflict(home.begin_apply(&[]).end(), "service web is not stopped, and nothing was changed");
    assert!(!start.is_over(), "{line}: it was not held");
    drop(hold);
    data(start.end());
    is_the_original(&home, &there);
    is_the_version(&home, "value-one");
}

/// It says so while the start waits, at once, and disturbs nothing.
fn status_in_a_start(lab: &Lab) {
    let home = Home::behind_proxy(lab, "bstatus", "serve 80", true);
    home.define("web", "serve 80", true, ONE);
    home.done("apply");
    let there = home.container().id;
    for nth in [1, 2] {
        let hold = home.proxy().hold(nth, At::Request, "/start");
        let mut start = home.begin_vm("start");
        let line = hold.reached(|| start.is_over()).expect("a container starts");
        assert_eq!(home.state(), "starting", "{line}");
        assert!(!start.is_over(), "{line}: it was not held");
        drop(hold);
        data(start.end());
        assert_eq!((home.get("/").start(), home.container().id), (nth, there.clone()), "{line}");
        is_the_version(&home, "value-one");
    }
}
