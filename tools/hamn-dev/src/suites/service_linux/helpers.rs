//! Helpers that look something up in the engine and do not do it: whatever
//! depends on their answer is refused, and none of them is left.
use super::home::{Got, Home, Lab, error};
use super::proxy::{At, Hold};
use super::{Scenario, When, scenario};
use serde_json::Value;

pub fn scenarios() -> Vec<Scenario> {
    let mut all = vec![scenario("helper_not_ready/routes_of_a_first_apply", When::Shared, |lab| {
        // The first reader of a service asks which kernel the engine has.
        refuses_a_first_apply(lab, "reader", 2, "routes", Fails::Late, "operationFailed");
    })];
    for (role, command) in [("receiver", "receive"), ("sender", "send")] {
        for fails in [Fails::Late, Fails::Killed] {
            let name = |what: &str| format!("helper_not_ready/{role}_{fails:?}_{what}").to_lowercase();
            all.push(scenario(name("in_a_start"), When::Shared, move |lab| refuses_a_start(lab, role, command, fails)));
            all.push(scenario(name("of_a_first_apply"), When::Shared, move |lab| {
                refuses_a_first_apply(lab, role, 1, command, fails, "isolationUnknown");
            }));
        }
    }
    all
}

const UNKNOWN: &str = "cannot tell whether the Docker Engine keeps networks apart";

#[derive(Clone, Copy, Debug)]
enum Fails {
    /// The engine starts it after the time for its answer.
    Late,
    /// As soon as it runs.
    Killed,
}

/// Lets the `nth` helper of `web` with this role fail, whose first word has to be
/// `command`. `is_over`: of whoever asks for it.
fn fail(home: &Home, role: &str, nth: usize, command: &str, fails: Fails, mut is_over: impl FnMut() -> bool) {
    let next = |has: &str| home.proxy().hold(1, At::Answer, has);
    let name = format!(".web.probe-{role}");
    let mut hold: Hold = next(&name);
    let mut made = 0;
    let there: Value = loop {
        let line = hold.reached(&mut is_over).unwrap_or_else(|| panic!("no helper {name} was made"));
        let probes = home.probes();
        let probe = probes.iter().find(|probe| line.contains("/create?") && probe.name.ends_with(&name));
        made += usize::from(probe.is_some());
        if let Some(probe) = probe.filter(|_| made == nth) {
            break home.engine.get(&format!("/containers/{}/json", probe.id)).expect("a helper");
        }
        hold = next(&name);
    };
    assert_eq!(there["Config"]["Cmd"][0], command, "another helper: {}", there["Config"]);
    let id = there["Id"].as_str().expect("an ID");
    match fails {
        Fails::Late => {
            let start = home.proxy().hold(1, At::Request, &format!("{id}/start"));
            drop(hold);
            start.reached(&mut is_over).expect("the helper was not started");
            home.until("refused", 60, is_over);
        }
        Fails::Killed => {
            let started = next(&format!("{id}/start"));
            drop(hold);
            started.reached(&mut is_over).expect("the helper was not started");
            home.engine.change("POST", &format!("/containers/{id}/kill"));
        }
    }
}

/// Under other conditions than those of the last time a start and a wake try
/// again whether other containers are kept out. What cannot be told refuses both,
/// and the service does not run for a moment.
fn refuses_a_start(lab: &Lab, role: &str, command: &str, fails: Fails) {
    let home = Home::behind_proxy(lab, "unready", "serve 80", true).started();
    home.sleep_now();
    let networks = home.networks();
    let last = || home.engine.get(&format!("/containers/{}/json", home.container().id)).expect("a container")["State"].take();
    let before = last();
    let is_as_before = |when: &str| {
        home.nothing_is_on(when);
        assert_eq!((last(), home.networks()), (before.clone(), networks.clone()), "{when}");
    };

    home.isolation_is_old();
    let mut start = home.begin_vm("start");
    fail(&home, role, 1, command, fails, || start.is_over());
    let failure = error(start.end());
    eprintln!("   {}", failure["message"]);
    assert!(failure["message"].as_str().is_some_and(|text| text.contains(UNKNOWN)), "{failure}");
    home.until("asleep", 40, || home.is_asleep());
    is_as_before("after a start that was refused");

    home.isolation_is_old();
    let client = home.client("/");
    fail(&home, role, 1, command, fails, || client.is_finished());
    let got = client.join().unwrap();
    assert!(matches!(got, Got::Answer(503, _)), "{got:?}");
    home.until("asleep", 40, || home.is_asleep());
    is_as_before("after a wake that was refused");

    // Every helper does what it is for.
    home.done("start");
    assert_eq!(home.get("/").start(), 2);
    home.stopped("after vm stop");
}

/// Nothing of the service is made or registered.
fn refuses_a_first_apply(lab: &Lab, role: &str, nth: usize, command: &str, fails: Fails, code: &str) {
    let home = Home::behind_proxy(lab, "unready", "serve 80", true);
    // Only for the hash of this home.
    home.define("caller", "serve 80", true, "");
    home.done_of("caller", "apply");
    let there = || (home.containers(), home.networks(), home.engine.tags(&home.hash().expect("a registered service")));
    let before = there();
    let mut apply = home.begin_vm("apply");
    fail(&home, role, nth, command, fails, || apply.is_over());
    let failure = error(apply.end());
    eprintln!("   {}", failure["message"]);
    assert_eq!(failure["code"], code, "{failure}");
    assert_eq!(there(), before, "{failure}");
    assert!(!home.folder().exists(), "web is registered");
    let home = home.started();
    home.stopped("after vm stop");
}
