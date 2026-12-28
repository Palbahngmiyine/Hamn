//! `vm stop` of a service that runs while one of its records cannot be read: the
//! address is closed whatever it is, the answer says what is not known, and the
//! record stays as it was found.
use super::beside::definition;
use super::home::{Home, Lab, data, error};
use super::replace::{ONE, has, is_the_original, record, replaced, running, value};
use super::{Scenario, When, scenario};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::net::TcpStream;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("damaged_record/config", When::Shared, config),
        scenario("damaged_record/engine", When::Shared, engine),
        scenario("damaged_record/replacement", When::Shared, replacement),
    ]
}

/// Neither YAML nor JSON.
const DAMAGED: &str = "{\"schemaVersion\": [1,\n";

/// `web` with `value-one` runs, and the service `other` is registered, whose
/// records still name this HOME. With the ID of the container of `web` and a
/// connection that keeps it awake.
fn service<'a>(lab: &'a Lab, label: &str) -> (Home<'a>, String, TcpStream) {
    let home = Home::new(lab, label, "serve 80", true);
    home.define("other", "serve 80", true, "");
    home.done_of("other", "apply");
    let home = running(home, "serve 80", ONE);
    let there = home.container().id;
    let client = TcpStream::connect(("127.0.0.1", home.port)).expect("the address is open");
    (home, there, client)
}
/// Damages a record in its place. Gives it with what was in it.
fn damage(home: &Home, file: &str) -> (PathBuf, Vec<u8>) {
    let path = home.folder().join(file);
    let before = fs::read(&path).unwrap_or_default();
    // Private, else that is what is told.
    let opened = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path);
    opened.and_then(|mut opened| opened.write_all(DAMAGED.as_bytes())).expect("damage a record");
    (path, before)
}
/// Closed, with nothing on and the container of `there` alone.
fn is_off(home: &Home, there: &str, when: &str) {
    home.refused(when);
    home.nothing_is_on(when);
    assert_eq!(home.container().id, there, "{when}");
    assert!(home.probes().is_empty() && home.units().is_empty(), "{when}: {:?}", home.units());
}
/// With the record that was there before it works again, and nothing was lost.
fn works_again(home: &Home, there: &str) {
    assert_eq!(home.state(), "stopped");
    home.done("start");
    is_the_original(home, there);
    assert!(definition(home).contains("value-one") && !record(home));
    home.stopped("at the end");
}
fn says(told: &Value, words: &[&str]) {
    let text = told.as_str().unwrap_or_default();
    assert!(words.iter().all(|word| text.contains(word)), "not all of {words:?}: {told}");
}

/// The definition is not needed for a stop, which succeeds. What the service is
/// without one, nobody can tell.
fn config(lab: &Lab) {
    let (home, there, client) = service(lab, "dconfig");
    let (path, before) = damage(&home, "config.yaml");
    let is_unknown = |answer: Value| {
        assert_eq!(answer["state"], "unknown", "{answer}");
        says(&answer["configurationError"], &["config.yaml"]);
    };
    is_unknown(home.done("status"));
    drop(client);
    is_unknown(home.done("stop"));
    is_off(&home, &there, "after vm stop with a damaged definition");
    let failure = error(home.vm("start"));
    assert_eq!(failure["code"], "configurationInvalid", "{failure}");
    is_off(&home, &there, "after a start that failed");
    assert_eq!(fs::read(&path).unwrap(), DAMAGED.as_bytes());
    fs::write(&path, before).unwrap();
    works_again(&home, &there);
}

/// No engine can be asked, so the stop fails and says what it has done and what is
/// not confirmed. The run knew its engine and has ended the container.
fn engine(lab: &Lab) {
    let (home, there, client) = service(lab, "dengine");
    let (path, before) = damage(&home, "service-engine.json");
    assert_eq!(home.container().state, "running", "the container is not found with this record");
    let is_told = ["service-engine.json is damaged", "vm delete --forget --profile web"];
    let answer = home.done("status");
    assert_eq!(answer["state"], "running", "{answer}");
    says(&answer["recordError"], &is_told);
    drop(client);
    let failure = error(home.vm("stop"));
    assert_eq!(failure["code"], "recordInvalid", "{failure}");
    says(&failure["message"], &is_told);
    says(&failure["message"], &["its address is closed, and nothing confirms that its container has ended"]);
    is_off(&home, &there, "after vm stop with a damaged engine record");
    assert_eq!(home.state(), "stopped");
    let failure = error(home.vm("start"));
    assert_eq!(failure["code"], "recordInvalid", "{failure}");
    is_off(&home, &there, "after a start that failed");
    assert_eq!(fs::read(&path).unwrap(), DAMAGED.as_bytes());
    fs::write(&path, before).unwrap();
    home.stopped("with the engine record of before");
    works_again(&home, &there);
}

/// It matters for the next replacement alone, which is refused as long as it is
/// there. A stop and a start do their work and leave it.
fn replacement(lab: &Lab) {
    let (home, there, client) = service(lab, "dreplace");
    let (path, _) = damage(&home, "service-replacement.json");
    let is_told = ["service-replacement.json is damaged"];
    let tells = |answer: Value, state: &str| {
        assert_eq!(answer["state"], state, "{answer}");
        says(&answer["replacement"]["error"], &is_told);
    };
    tells(home.done("status"), "running");
    drop(client);
    tells(home.done("stop"), "stopped");
    is_off(&home, &there, "after vm stop with a damaged replacement record");
    home.edit("value-one", "value-two");
    let failure = error(replaced(&home));
    assert_eq!(failure["code"], "recordInvalid", "{failure}");
    says(&failure["message"], &is_told);
    is_off(&home, &there, "after a replacement that was refused");
    home.done("start");
    is_the_original(&home, &there);
    assert_eq!(fs::read(&path).unwrap(), DAMAGED.as_bytes());

    fs::remove_file(&path).unwrap();
    data(replaced(&home));
    assert_eq!((value(&home), home.get("/").start()), (has("value-two"), 1));
    home.container();
    assert!(definition(&home).contains("value-two") && !record(&home));
    assert!(!home.folder().join("service-answered.json").exists());
    home.stopped("at the end");
}
