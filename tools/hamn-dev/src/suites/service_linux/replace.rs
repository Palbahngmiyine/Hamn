//! `vm apply --start` over a service that is there: what the new version gets,
//! the way back, and what a killed one leaves to the next command.
use super::app;
use super::home::{Begun, Got, Home, Lab, data, error};
use super::proxy::{At, Hold};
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
        scenario("kill_replacement/memory_after_env", When::Shared, memory_after_env),
        scenario("kill_replacement/the_original_again", When::Shared, the_original_again),
        scenario("kill_replacement/that_a_connection_wakes", When::Shared, that_a_connection_wakes),
    ];
    for (name, change) in [("kill_replacement", Next::Value), ("kill_limits", Next::Limits)] {
        for point in [Point::Preparing, Point::Stopping, Point::Written, Point::Starting] {
            for act in [Act::Start, Act::Stop, Act::Delete, Act::Apply] {
                let title = format!("{name}/{point:?}_{act:?}").to_lowercase();
                all.push(scenario(title, When::Shared, move |lab| killed(lab, point, act, change)));
            }
        }
    }
    all
}

const VARIABLE: &str = "LX_VALUE";
pub const ONE: &str = "  env: {LX_VALUE: value-one}\n";
const TWO: &str = "  env: {LX_VALUE: value-two}\n";
const LOST: &str = "every file written outside the data volume is lost";

pub fn has(got: &str) -> Got {
    Got::Answer(200, got.to_owned())
}
/// The value that the version has which answers.
pub fn value(home: &Home) -> Got {
    home.get(&format!("/env/{VARIABLE}"))
}
/// With `more` in its definition, and `old` on its root disk.
pub fn running<'a>(home: Home<'a>, mode: &str, more: &str) -> Home<'a> {
    home.define("web", mode, true, more);
    let home = home.started();
    home.get("/keep/old").start();
    home
}
pub fn replaced(home: &Home) -> Value {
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
pub fn record(home: &Home) -> bool {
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

/// What the error and the log show is of the version that failed, without its
/// secret.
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
    let order = ["listening, start 1", "its value: [redacted]", "listening, start 2"].map(|text| log.find(text));
    assert!(order.iter().all(Option::is_some) && order.is_sorted(), "{log}");
    assert!(!log.contains("hidden-three") && !home.vm("logs").to_string().contains("hidden-three"), "{log}");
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

/// Where a `vm apply --start` is held, and killed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    /// Nothing is written yet. For a new container: the engine has made it, and
    /// nobody knows its ID.
    Preparing,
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
/// What the replacement changes that is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    /// `value-two`, which needs a new container.
    Value,
    /// The same, and it ends with 7 at once.
    Broken,
    /// 160 MiB for the same container.
    Limits,
}
impl Next {
    fn write(self, home: &Home) {
        match self {
            Self::Value => home.edit("value-one", "value-two"),
            Self::Broken => home.edit("value-one", &format!("value-two, {}: \"7\"", app::ENDS)),
            Self::Limits => home.edit("memoryMiB: 128", "memoryMiB: 160"),
        }
    }
    /// Only the config.yaml of the new version has it.
    fn mark(self) -> &'static str {
        if self == Self::Limits { "memoryMiB: 160" } else { "value-two" }
    }
}
/// A replacement that waits for the answer to `line`.
pub struct Held<'a> {
    pub home: Home<'a>,
    /// ID of the container of the version with `value-one` and 128 MiB, which ran.
    pub there: String,
    pub apply: Begun,
    pub line: String,
    point: Point,
    hold: Hold,
    /// Keeps the old version awake.
    client: TcpStream,
}
impl<'a> Held<'a> {
    pub fn go_on(self) -> (Home<'a>, String, Begun) {
        if matches!(self.point, Point::Preparing | Point::Stopping) {
            self.client.shutdown(Shutdown::Both).expect("end the connection");
        }
        drop(self.hold);
        (self.home, self.there, self.apply)
    }
}
pub fn held<'a>(lab: &'a Lab, label: &str, point: Point, change: Next) -> Held<'a> {
    let home = running(Home::behind_proxy(lab, label, "serve 80", true), "serve 80", ONE);
    let there = home.container().id;
    change.write(&home);
    let config = || fs::read_to_string(home.folder().join("config.yaml")).expect("a stored definition");
    let is_written = || config().contains(change.mark());
    let next = || match point {
        Point::Preparing if change != Next::Limits => home.proxy().hold(1, At::Answer, "/containers/create"),
        Point::Stopping => home.proxy().hold(1, At::Request, "/stop"),
        Point::Preparing | Point::Written => home.proxy().hold(1, At::Request, ""),
        // Those of helpers and probes as well.
        Point::Starting => home.proxy().hold(1, At::Request, "/start"),
    };
    let mut hold = next();
    // Else it can be asleep by then, and nothing has to be stopped.
    let client = TcpStream::connect(("127.0.0.1", home.port)).expect("the address is open");
    let mut apply = home.begin_apply(&["--start"]);
    let line = loop {
        let line = hold.reached(|| apply.is_over()).expect("the replacement was not held");
        let is_there = match point {
            Point::Preparing => change == Next::Limits || !the_new_one(&home).is_empty(),
            Point::Stopping => record(&home),
            Point::Written => is_written(),
            Point::Starting => {
                let started = if change == Next::Limits { there.clone() } else { the_new_one(&home) };
                is_written() && line.contains(&started)
            }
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
    let is_later = matches!(point, Point::Written | Point::Starting);
    assert!(record(&home) == (point != Point::Preparing) && is_written() == is_later, "{line}");
    Held { home, there, apply, line, point, hold, client }
}
/// The replacement is killed there. With the ID of the container that ran.
fn interrupted<'a>(lab: &'a Lab, label: &str, point: Point, change: Next) -> (Home<'a>, String) {
    let Held { home, there, apply, hold, client, .. } = held(lab, label, point, change);
    apply.kill();
    match point {
        Point::Preparing | Point::Stopping => client.shutdown(Shutdown::Both).expect("end the connection"),
        Point::Written => drop(home.signal("service-run", libc::SIGKILL)),
        Point::Starting => home.kill_the_run(),
    }
    thread::sleep(Duration::from_millis(300));
    drop(hold);
    (home, there)
}
/// ID of the container that has never run.
fn the_new_one(home: &Home) -> String {
    let services = home.containers().into_iter().filter(|container| container.is_service());
    services.into_iter().find(|container| container.state == "created").map_or_else(String::new, |new| new.id)
}
fn services(home: &Home) -> usize {
    home.containers().iter().filter(|container| container.is_service()).count()
}

/// `value-one` again in its container, with its contents and 128 MiB.
pub fn is_the_original(home: &Home, there: &str) {
    assert_eq!((home.container().id.as_str(), memory_mib(home)), (there, 128));
    assert_eq!((value(home), home.get("/kept")), (has("value-one"), has("old")));
}

fn killed(lab: &Lab, point: Point, act: Act, change: Next) {
    let label = format!("k{change:?}{}{}", point as u8, act as u8).to_lowercase();
    let (home, there) = interrupted(lab, &label, point, change);
    let is_later = matches!(point, Point::Written | Point::Starting);
    let is_new = is_later && change == Next::Value;
    // The version that is registered answers, in its container.
    let answers = || {
        home.done("start");
        if point == Point::Preparing && matches!(act, Act::Start) {
            assert_eq!(home.get("/").start(), 1, "the one that ran was disturbed");
        }
        assert_eq!(value(&home), has(if is_new { "value-two" } else { "value-one" }));
        assert!(!record(&home), "it has answered");
        if point == Point::Preparing {
            // What was made for the other one goes with the next registration.
            assert_eq!(services(&home), if change == Next::Value { 2 } else { 1 }, "{:?}", home.containers());
            home.define("web", "serve 80", true, ONE);
            home.done("apply");
        }
        if is_new {
            assert_ne!(home.container().id, there);
        } else if is_later {
            assert_eq!((home.container().id, memory_mib(&home), home.get("/kept")), (there.clone(), 160, has("old")));
        } else {
            is_the_original(&home, &there);
        }
    };
    match act {
        Act::Start => answers(),
        Act::Stop => {
            home.stopped("after vm stop");
            // What answered last can still come back.
            let count = if change == Next::Value { 2 } else { 1 };
            let is_kept = record(&home) == (point != Point::Preparing);
            assert!(services(&home) == count && is_kept, "{:?}", home.containers());
            assert_eq!(home.networks().len(), 1);
            answers();
        }
        Act::Delete => {
            home.done("delete");
            home.refused("after vm delete");
            home.nothing_is_on("after vm delete");
            let hash = home.hash().expect("the record of a deleted service");
            assert!(home.containers().is_empty() && home.engine.tags(&hash).is_empty() && !record(&home));
            assert!(home.networks().is_empty(), "{:?}", home.networks());
        }
        // The same again, for which nothing is in the way.
        Act::Apply if point == Point::Preparing => {
            data(replaced(&home));
            assert!(!record(&home));
            if change == Next::Limits {
                assert_eq!((home.container().id, memory_mib(&home), home.get("/kept")), (there, 160, has("old")));
            } else {
                assert_ne!(home.container().id, there);
                assert_eq!((value(&home), home.get("/").start()), (has("value-two"), 1));
            }
        }
        Act::Apply if change == Next::Limits => {
            home.edit("value-one", &format!("value-one, {}: \"7\"", app::ENDS));
            let details = gone_back(&home, replaced(&home), "operationFailed");
            assert_eq!(details["exitCode"], 7, "{details}");
            is_the_original(&home, &there);
        }
        Act::Apply => {
            home.define("web", "exit 3", true, TWO);
            let details = gone_back(&home, replaced(&home), "operationFailed");
            assert_eq!(details["exitCode"], 3, "{details}");
            is_the_original(&home, &there);
        }
    }
}
/// The version whose environment is wrong never answers, and then gets more
/// memory alone, which does not help it. The record decides the way back, and not
/// what was changed last.
fn memory_after_env(lab: &Lab) {
    let (home, there) = interrupted(lab, "memoryenv", Point::Starting, Next::Broken);
    Next::Limits.write(&home);
    let answer = replaced(&home);
    assert!(!answer.to_string().contains(LOST), "a third container was made: {answer}");
    let details = gone_back(&home, answer, "operationFailed");
    assert_eq!((&details["stage"], &details["exitCode"]), (&json!("start"), &json!(7)), "{details}");
    is_the_original(&home, &there);
}
/// Its container is there with its contents, and nothing else is.
fn the_original_again(lab: &Lab) {
    let (home, _) = interrupted(lab, "original", Point::Starting, Next::Value);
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
    let (home, _) = interrupted(lab, "woken", Point::Starting, Next::Value);
    if home.get("/") == Got::Refused {
        panic!("the address is closed");
    }
    assert_eq!(value(&home), has("value-two"));
    home.get("/keep/new").start();
    home.define("web", "exit 3", true, TWO);
    gone_back(&home, replaced(&home), "operationFailed");
    assert_eq!((value(&home), home.get("/kept")), (has("value-two"), has("new")));
}
