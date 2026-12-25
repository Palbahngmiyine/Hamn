//! `vm apply --start` over a service that is there: what the new version gets,
//! the way back, and what a killed one leaves to the next command.
use super::home::{Got, Home, Lab, data, error};
use super::proxy::At;
use super::{Scenario, When, scenario};
use serde_json::{Value, json};
use std::fs;
use std::net::{Shutdown, TcpStream};
use std::thread;
use std::time::Duration;

pub fn scenarios() -> Vec<Scenario> {
    let mut all = vec![
        scenario("replace_limits/that_answers", When::Shared, limits_that_answer),
        scenario("replace_limits/that_fails", When::Shared, limits_that_fail),
        scenario("replace_env", When::Shared, env),
        scenario("replace_secret", When::Shared, secret),
        scenario("replace_failure/that_ends", When::Shared, failure_that_ends),
        scenario("replace_failure/without_a_port", When::Shared, failure_without_a_port),
        scenario("replace_failure/cancelled", When::Shared, cancelled),
        scenario("replace_failure/without_the_time", When::Shared, without_the_time),
        scenario("kill_replacement/the_original_again", When::Shared, the_original_again),
        scenario("kill_replacement/that_a_connection_wakes", When::Shared, that_a_connection_wakes),
    ];
    for point in [Point::Stopping, Point::Written, Point::Starting] {
        for act in [Act::Start, Act::Stop, Act::Delete, Act::Apply] {
            let title = format!("kill_replacement/{point:?}_{act:?}").to_lowercase();
            all.push(scenario(title, When::Shared, move |lab| killed(lab, point, act)));
        }
    }
    all
}

const VARIABLE: &str = "LX_VALUE";
const ONE: &str = "  env: {LX_VALUE: value-one}\n";
const TWO: &str = "  env: {LX_VALUE: value-two}\n";
const LOST: &str = "every file written outside the data volume is lost";

fn has(got: &str) -> Got {
    Got::Answer(200, got.to_owned())
}
/// The value that the version has which answers.
fn value(home: &Home) -> Got {
    home.get(&format!("/env/{VARIABLE}"))
}
/// With `more` in its definition, and `old` on its root disk.
fn running<'a>(home: Home<'a>, mode: &str, more: &str) -> Home<'a> {
    home.define("web", mode, true, more);
    let home = home.started();
    home.get("/keep/old").start();
    home
}
fn replaced(home: &Home) -> Value {
    home.begin_apply(&["--start"]).end()
}
fn warnings(answer: &Value) -> String {
    answer["warnings"].to_string()
}
fn memory_mib(home: &Home) -> u64 {
    let container = home.engine.get(&format!("/containers/{}/json", home.container().id)).expect("a container");
    container["HostConfig"]["Memory"].as_u64().expect("a limit") >> 20
}
fn logs(home: &Home) -> String {
    fs::read_to_string(home.folder().join("logs/service.log")).expect("a log")
}
fn record(home: &Home) -> bool {
    home.folder().join("service-replacement.json").exists()
}
/// It went back to the version that ran, and says why. That one can have been
/// asleep, when this computer was slow.
fn gone_back(home: &Home, answer: Value, code: &str) -> Value {
    let mut failure = error(answer);
    assert_eq!(failure["code"], code, "{failure}");
    let message = failure["message"].as_str().expect("a message");
    assert!(message.contains("the previous version of service web is back and "), "{failure}");
    let details = failure["details"].take();
    assert_eq!((&details["rolledBack"], &details["previousRunning"]), (&json!(true), &json!(true)), "{details}");
    assert!(!record(home), "a replacement is left");
    home.container();
    details
}

/// The container stays, with its contents and another limit.
fn limits_that_answer(lab: &Lab) {
    let home = running(Home::new(lab, "limits", "serve 80", true), "serve 80", "");
    let there = home.container().id;
    home.edit("memoryMiB: 128", "memoryMiB: 160");
    let answer = data(replaced(&home));
    assert_eq!((&answer["action"], &answer["started"]), (&json!("configure"), &json!(true)), "{answer}");
    assert!(!warnings(&answer).contains(LOST), "{answer}");
    assert_eq!((home.container().id, memory_mib(&home)), (there, 160));
    assert_eq!((home.get("/").start(), home.get("/kept")), (2, has("old")));
    home.stopped("at the end");
}
/// The way back keeps what the new limits wrote: it is the same container.
fn limits_that_fail(lab: &Lab) {
    let home = running(Home::new(lab, "limitsback", "gap 80", true), "gap 80", "");
    let there = home.container().id;
    home.edit("memoryMiB: 128", "memoryMiB: 160");
    let details = gone_back(&home, replaced(&home), "operationFailed");
    assert_eq!((&details["stage"], &details["exitCode"]), (&json!("start"), &json!(5)), "{details}");
    assert_eq!((home.container().id, memory_mib(&home)), (there, 128));
    // The start that failed counts there too.
    assert_eq!((home.get("/").start(), home.get("/kept")), (3, has("old")));
}

/// A new container, which both the dry run and the answer say.
fn env(lab: &Lab) {
    let home = running(Home::new(lab, "env", "serve 80", true), "serve 80", ONE);
    let there = home.container().id;
    home.edit("value-one", "value-two");
    let answer = data(home.begin_apply(&["--dry-run"]).end());
    assert!(warnings(&answer).contains(LOST), "{answer}");
    assert_eq!((home.container().id, value(&home), home.get("/").start()), (there.clone(), has("value-one"), 1));
    let answer = data(replaced(&home));
    assert!(warnings(&answer).contains(LOST), "{answer}");
    assert!(!answer.to_string().contains("value-"), "{answer}");
    assert_ne!(home.container().id, there);
    assert_eq!((value(&home), home.get("/").start()), (has("value-two"), 1));
    assert!(matches!(home.get("/kept"), Got::Cut(_)), "the contents are still there");
    home.sleep_now();
    assert_eq!(home.get("/").start(), 2);
}

/// Only the value is another one.
fn secret(lab: &Lab) {
    let home = Home::new(lab, "secret", "serve 80", true);
    home.define("web", "serve 80", true, &format!("  secretEnv: [{VARIABLE}]\n"));
    let apply = |value: Option<&str>| {
        let given: Vec<_> = value.iter().map(|value| (VARIABLE, *value)).collect();
        let answer = home.begin_apply_with(&["--start"], &given).end();
        assert!(!answer.to_string().contains("hidden-"), "{answer}");
        data(answer)
    };
    apply(Some("hidden-one"));
    assert_eq!(value(&home), has("hidden-one"));
    let answer = apply(Some("hidden-two"));
    assert_eq!(answer["action"], "configure", "{answer}");
    assert!(warnings(&answer).contains("secretEnv changed"), "{answer}");
    assert_eq!((value(&home), home.get("/").start()), (has("hidden-two"), 1));
    // Not in this environment: the one that is stored stays.
    let there = home.container().id;
    assert_eq!(apply(None)["action"], "none");
    assert_eq!((home.container().id, value(&home), home.get("/").start()), (there, has("hidden-two"), 1));
    // The environment of its container is the one place in the engine that has it.
    let hash = home.hash().unwrap();
    let mut told: Vec<String> =
        ["/networks?", "/volumes?"].iter().flat_map(|list| home.engine.labelled(list, &hash)).map(|row| row.to_string()).collect();
    let containers = home.containers();
    assert!(containers.iter().any(|container| !container.is_service()), "no helper: {containers:?}");
    for container in &containers {
        let mut found = home.engine.get(&format!("/containers/{}/json", container.id)).expect("a container");
        if container.is_service() {
            let environment = found["Config"]["Env"].take().to_string();
            assert!(environment.contains("hidden-two"), "{environment}");
        }
        told.push(found.to_string());
    }
    for told in told {
        assert!(!told.contains("hidden-"), "{told}");
    }
    for told in [home.vm("status").to_string(), home.vm("logs").to_string(), home.journal()] {
        assert!(!told.contains("hidden-"), "{told}");
    }
}

/// What the error shows is of the version that failed, without its secret; the
/// log has all of it.
fn failure_that_ends(lab: &Lab) {
    let home = running(Home::new(lab, "ends", "serve 80", true), "serve 80", ONE);
    let there = home.container().id;
    home.define("web", &format!("tell {VARIABLE}"), true, &format!("  secretEnv: [{VARIABLE}]\n"));
    let given = [(VARIABLE, "hidden-three")];
    let answer = home.begin_apply_with(&["--start"], &given).end();
    assert!(!answer.to_string().contains("hidden-three"), "{answer}");
    let details = gone_back(&home, answer, "operationFailed");
    assert_eq!((&details["stage"], &details["exitCode"]), (&json!("start"), &json!(6)), "{details}");
    assert_eq!(details["output"], json!(["its value: [redacted]"]));
    assert_eq!(home.container().id, there);
    assert_eq!((value(&home), home.get("/").start(), home.get("/kept")), (has("value-one"), 2, has("old")));
    let log = logs(&home);
    let order = ["listening, start 1", "its value: ", "listening, start 2"].map(|text| log.find(text));
    assert!(order[0].is_some() && order.is_sorted(), "{log}");
}
fn failure_without_a_port(lab: &Lab) {
    let home = running(Home::new(lab, "noport", "serve 80", true), "serve 80", ONE);
    home.define("web", "never", true, ONE);
    let details = gone_back(&home, replaced(&home), "operationFailed");
    assert_eq!((&details["waitedForPort"], &details["listening"]), (&json!(80), &json!([])), "{details}");
    assert_eq!(details["output"], json!(["opens no port"]));
    assert_eq!((home.get("/").start(), home.get("/kept")), (2, has("old")));
}
fn cancelled(lab: &Lab) {
    let home = running(Home::new(lab, "cancel", "serve 80", true), "serve 80", ONE);
    home.define("web", "never", true, ONE);
    let apply = home.begin_apply(&["--start"]);
    home.until("the new version runs", 40, || logs(&home).contains("opens no port"));
    apply.interrupt();
    gone_back(&home, apply.end(), "cancelled");
    assert_eq!((home.get("/").start(), home.get("/kept")), (2, has("old")));
}
/// Too little for both ways: refused while the service goes on.
fn without_the_time(lab: &Lab) {
    let home = running(Home::new(lab, "time", "serve 80", true), "serve 80", ONE);
    let there = home.container().id;
    home.edit("value-one", "value-two");
    let client = home.client("/wait/10");
    home.until("the client is counted", 10, || home.done("status")["openConnections"] == 1);
    let failure = error(home.begin_apply(&["--start", "--timeout", "60"]).end());
    assert!(failure["message"].as_str().unwrap_or_default().contains("nothing was stopped or changed"), "{failure}");
    assert_eq!(failure["details"]["stage"], "stop", "{failure}");
    assert_eq!(client.join().unwrap().start(), 1);
    assert_eq!((home.container().id, value(&home), record(&home)), (there, has("value-one"), false));
}

/// Where a `vm apply --start` is killed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Point {
    /// The old version is being stopped, and is still the registered one.
    Stopping,
    /// The new version is registered. If it has a run already, that one is killed
    /// too: it would go on, and answer.
    Written,
    /// Its container is about to start; its run is killed too.
    Starting,
}
#[derive(Clone, Copy, Debug)]
enum Act {
    Start,
    Stop,
    Delete,
    Apply,
}
/// The version with `value-one` runs, and the replacement by that with
/// `value-two` is killed.
fn interrupted<'a>(lab: &'a Lab, label: &str, point: Point) -> Home<'a> {
    let home = running(Home::behind_proxy(lab, label, "serve 80", true), "serve 80", ONE);
    home.edit("value-one", "value-two");
    let config = || fs::read_to_string(home.folder().join("config.yaml")).expect("a stored definition");
    let is_written = || config().contains("value-two");
    let next = || {
        home.proxy().hold(1, At::Request, match point {
            Point::Stopping => "/stop",
            Point::Written => "",
            // Those of helpers and probes as well.
            Point::Starting => "/start",
        })
    };
    let mut hold = next();
    // Else it can be asleep by then, and nothing has to be stopped.
    let client = TcpStream::connect(("127.0.0.1", home.port)).expect("the address is open");
    let mut apply = home.begin_apply(&["--start"]);
    let line = loop {
        let line = hold.reached(|| apply.is_over()).expect("the replacement was not held");
        let is_there = match point {
            Point::Stopping => record(&home),
            Point::Written => is_written(),
            Point::Starting => is_written() && line.contains(&the_new_one(&home)),
        };
        if is_there {
            break line;
        }
        if line.contains("/stop") {
            client.shutdown(Shutdown::Both).expect("end the connection");
        }
        // The next one is wanted before this one goes on.
        hold = next();
    };
    eprintln!("   {point:?}: {line}");
    assert!(record(&home) && is_written() == (point != Point::Stopping), "{line}");
    apply.kill();
    match point {
        Point::Stopping => client.shutdown(Shutdown::Both).expect("end the connection"),
        Point::Written => drop(home.signal("service-run", libc::SIGKILL)),
        Point::Starting => home.kill_the_run(),
    }
    thread::sleep(Duration::from_millis(300));
    drop(hold);
    home
}
/// ID of the container that has never run.
fn the_new_one(home: &Home) -> String {
    let services = home.containers().into_iter().filter(|container| container.is_service());
    services.into_iter().find(|container| container.state == "created").map_or_else(String::new, |new| new.id)
}
fn services(home: &Home) -> usize {
    home.containers().iter().filter(|container| container.is_service()).count()
}

fn killed(lab: &Lab, point: Point, act: Act) {
    let label = format!("kr{}{}", point as u8, act as u8);
    let home = interrupted(lab, &label, point);
    // The one that is registered.
    let present = if point == Point::Stopping { "value-one" } else { "value-two" };
    let answers = || {
        home.done("start");
        assert_eq!(value(&home), has(present));
        home.container();
        assert!(!record(&home), "it has answered");
        if point == Point::Stopping {
            assert_eq!(home.get("/kept"), has("old"));
        }
    };
    match act {
        Act::Start => answers(),
        Act::Stop => {
            home.stopped("after vm stop");
            // What answered last can still come back.
            assert!(services(&home) == 2 && record(&home), "{:?}", home.containers());
            answers();
        }
        Act::Delete => {
            home.done("delete");
            home.refused("after vm delete");
            home.nothing_is_on("after vm delete");
            let hash = home.hash().expect("the record of a deleted service");
            assert!(home.containers().is_empty() && home.engine.tags(&hash).is_empty() && !record(&home));
        }
        Act::Apply => {
            home.define("web", "exit 3", true, TWO);
            let details = gone_back(&home, replaced(&home), "operationFailed");
            assert_eq!(details["exitCode"], 3, "{details}");
            assert_eq!((value(&home), home.get("/kept")), (has("value-one"), has("old")));
        }
    }
}
/// Its container is there with its contents, and nothing else is.
fn the_original_again(lab: &Lab) {
    let home = interrupted(lab, "original", Point::Starting);
    home.edit("value-two", "value-one");
    let answer = data(replaced(&home));
    assert!(!warnings(&answer).contains(LOST), "{answer}");
    assert_eq!((value(&home), home.get("/kept"), home.get("/").start()), (has("value-one"), has("old"), 2));
    home.container();
    assert!(!record(&home));
}
/// The new version has answered then, without any command, and is the one to come
/// back to.
fn that_a_connection_wakes(lab: &Lab) {
    let home = interrupted(lab, "woken", Point::Starting);
    if home.get("/") == Got::Refused {
        panic!("the address is closed");
    }
    assert_eq!(value(&home), has("value-two"));
    home.get("/keep/new").start();
    home.define("web", "exit 3", true, TWO);
    gone_back(&home, replaced(&home), "operationFailed");
    assert_eq!((value(&home), home.get("/kept")), (has("value-two"), has("new")));
}
