//! The address: no connection is lost, and it stays as `vm start` and `vm stop`
//! say, whatever happens to a run.
use super::home::{Got, Home, IDLE, Lab, error, free_port, runtime_units, served, sudo, systemctl, user, user_units};
use super::proxy::At;
use super::{Scenario, When, scenario};
use std::io::Write;
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::{Duration, Instant};
use std::{fs, thread};

pub fn scenarios() -> Vec<Scenario> {
    let mut all = vec![
        scenario("e1_queue/fifty_wait_at_a_kill", When::Shared, fifty_wait_at_a_kill),
        scenario("e1_queue/start_replaces_the_run", When::Shared, start_replaces_the_run),
        scenario("e1_queue/four_hundred_at_a_wake", When::Alone, four_hundred_at_a_wake),
        scenario("e2_address_stays_open/no_program", When::Shared, |lab| broken_program(lab, None)),
        scenario("e2_address_stays_open/exits_with_0", When::Shared, |lab| broken_program(lab, Some("exit 0"))),
        scenario("e2_address_stays_open/dies_of_a_signal", When::Shared, |lab| {
            broken_program(lab, Some("kill -TERM $$"))
        }),
        scenario("e2_address_stays_open/start_each_second", When::Shared, start_each_second),
        // Each daemon-reload, which every vm start and vm stop does, begins the
        // 10 s of the timer again.
        scenario("reopen/by_the_timer", When::Shared, reopens_by_the_timer),
        scenario("reopen/not_after_a_stop", When::Shared, stays_closed_after_a_stop),
        scenario("stop_from_su/manager_is_reached", When::Shared, stop_without_variables),
        scenario("stop_from_su/manager_is_not_reached", When::Shared, stop_without_a_manager),
        scenario("address_in_use", When::Shared, address_in_use),
        scenario("orphan_units", When::Shared, orphan_units),
        scenario("address_change/listen", When::Shared, listen_changes),
        scenario("address_change/at_login", When::Shared, at_login_changes),
    ];
    for first in 1..=LANES {
        all.push(scenario(format!("e1_queue/at_each_step_of_a_sleep_{first}"), When::Shared, move |lab| {
            connects_at_each_step(lab, first);
        }));
    }
    // Milliseconds around the moment at which an unused service begins to end.
    for (index, first) in [-20, -8, 4, 16].into_iter().enumerate() {
        all.push(scenario(format!("e1_queue/around_the_end_{index}"), When::Shared, move |lab| {
            connects_around_the_end(lab, first);
        }));
    }
    all
}

/// Homes that share the requests of one sleep, each with every fourth.
const LANES: usize = 4;

/// With the service `caller`, whose definition lets it connect to `web`.
fn with_a_caller(home: Home<'_>) -> Home<'_> {
    let home = home.started();
    home.define("caller", "serve 80", true, "  connects: [web]\n");
    home.done_of("caller", "apply");
    home
}

/// A run that ends is stopped at each of its requests, and clients come then.
fn connects_at_each_step(lab: &Lab, first: usize) {
    let home = with_a_caller(Home::behind_proxy(lab, "queue", "serve 80", true));
    let mut held = 0;
    // With the clean-up after it; what follows are its repetitions.
    for nth in (first..=32).step_by(LANES) {
        home.get("/").start();
        thread::sleep(Duration::from_secs(1));
        let hold = home.proxy().hold(nth, At::Request, "");
        let Some(line) = hold.reached(|| home.is_asleep()) else { break };
        let clients = [home.client("/"), home.client_of_the_mesh(), home.client("/"), home.client_of_the_mesh()];
        thread::sleep(Duration::from_millis(100));
        drop(hold);
        served(clients, &format!("{nth} {line}"));
        eprintln!("   {nth:2} {line}");
        held += 1;
    }
    assert!(held > 1, "only {held} requests were held");
}

fn connects_around_the_end(lab: &Lab, first: i64) {
    let home = with_a_caller(Home::new(lab, "end", "serve 80", true));
    let mut starts = Vec::new();
    for step in 0..6 {
        home.get("/").start();
        let end = Instant::now() + Duration::from_secs(IDLE);
        let offset = first + step * 2;
        let at = if offset < 0 {
            end - Duration::from_millis(offset.unsigned_abs())
        } else {
            end + Duration::from_millis(offset as u64)
        };
        thread::sleep(at.saturating_duration_since(Instant::now()));
        let clients = [home.client("/"), home.client_of_the_mesh()];
        starts.extend(served(clients, &format!("{offset} ms after the end")));
    }
    eprintln!("   from {first} ms: starts {starts:?}");
}

fn fifty_wait_at_a_kill(lab: &Lab) {
    let home = Home::behind_proxy(lab, "fifty", "serve 80", true).started();
    for nth in [1, 8, 15] {
        home.sleep_now();
        let hold = home.proxy().hold(nth, At::Request, "");
        let clients: Vec<_> = (0..50).map(|_| home.client("/")).collect();
        let line = hold.reached(|| clients.iter().all(|client| client.is_finished())).expect("a request");
        home.kill_the_run();
        drop(hold);
        served(clients, &line);
    }
}

/// `vm start` ends a run that is not ready, and what waits is served by the next.
fn start_replaces_the_run(lab: &Lab) {
    let home = with_a_caller(Home::behind_proxy(lab, "replaced", "serve 80", true));
    for nth in [1, 6, 12] {
        home.sleep_now();
        let hold = home.proxy().hold(nth, At::Request, "");
        let clients = [home.client("/"), home.client("/"), home.client_of_the_mesh()];
        let line = hold.reached(|| clients.iter().all(|client| client.is_finished())).expect("a request");
        let start = home.begin_vm("start");
        thread::sleep(Duration::from_millis(500));
        drop(hold);
        let answer = start.end();
        assert_eq!(answer["ok"], true, "{line}: {answer}");
        served(clients, &line);
    }
}

/// All of them wait in the queue of the socket and get an answer. A service has
/// places for 200 connections: who finds none is told to come again, or is reset
/// while 128 are being told.
fn four_hundred_at_a_wake(lab: &Lab) {
    let home = Home::behind_proxy(lab, "many", "serve 80", true).started();
    home.sleep_now();
    let hold = home.proxy().hold(1, At::Request, "");
    let clients: Vec<_> = (0..400).map(|_| home.client("/")).collect();
    hold.reached(|| clients.iter().all(|client| client.is_finished())).expect("a request");
    thread::sleep(Duration::from_secs(1));
    drop(hold);
    let got: Vec<Got> = clients.into_iter().map(|client| client.join().unwrap()).collect();
    let count = |wanted: Got| got.iter().filter(|got| **got == wanted).count();
    let (answered, told) = (count(Got::Answer(200, "start 2".into())), count(Got::Answer(503, "busy".into())));
    let reset = got.iter().filter(|got| matches!(got, Got::Cut(why) if why.contains("reset"))).count();
    let all_are_told = answered + told + reset == 400 && (reset == 0 || told >= 128);
    assert!(answered >= 200 && all_are_told, "{answered}, {told} and {reset} of {got:?}");
    assert_eq!(home.get("/").start(), 2);
}

/// The program is away, or something else is in its place. A client waits, the
/// socket is the same one all the time, and with the program the client is
/// served.
fn broken_program(lab: &Lab, script: Option<&str>) {
    let mut home = Home::new(lab, "broken", "serve 80", true);
    home.own_program();
    let home = home.started();
    home.sleep_now();
    let (socket, away) = (home.socket(), home.path.join("away"));
    fs::rename(&home.hamn, &away).unwrap();
    if let Some(script) = script {
        fs::write(&home.hamn, format!("#!/bin/sh\necho run >> {}\n{script}\n", home.path.join("runs").display()))
            .unwrap();
        fs::set_permissions(&home.hamn, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let (client, began) = (home.client("/"), Instant::now());
    while began.elapsed().as_secs() < 25 {
        assert_eq!(home.socket(), socket, "another socket after {:?}", began.elapsed());
        thread::sleep(Duration::from_millis(20));
    }
    assert!(!client.is_finished(), "{:?}", client.join().unwrap());
    if script.is_some() {
        let runs = fs::read_to_string(home.path.join("runs")).unwrap().lines().count();
        // `service-run` and `service-clean` of at least four attempts.
        assert!(runs >= 8, "only {runs} runs");
    }
    fs::rename(&away, &home.hamn).unwrap();
    assert_eq!(client.join().unwrap().start(), 2);
    assert_eq!(home.socket(), socket);
}

/// Without `reset-failed` the sixth start within 10 s would close the address.
fn start_each_second(lab: &Lab) {
    let home = Home::new(lab, "second", "serve 80", true).started();
    let socket = home.socket();
    for round in 0..12 {
        let next = Instant::now() + Duration::from_secs(1);
        // Every other one finds it asleep and runs it.
        if round % 2 == 0 {
            home.sleep_now();
        }
        home.done("start");
        assert_eq!(home.socket(), socket, "another socket in round {round}");
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    home.get("/").start();
}

/// A unit that cannot be run has an end without a clean-up, and systemd closes
/// the address: as when this user has no process left.
fn closed_by_systemd(home: &Home) {
    let folder = runtime_units().join(format!("{}.d", home.unit("service")));
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("broken.conf"), "[Service]\nEnvironmentFile=/nonexistent\n").unwrap();
    assert!(systemctl(&["daemon-reload"]).status.success());
    let client = home.client("/");
    home.until("closed", 10, || !home.listens());
    let status = home.done("status");
    assert_eq!(status["state"], "closed", "{status}");
    let got = client.join().unwrap();
    assert!(!matches!(got, Got::Answer(..)), "{got:?}");
    fs::remove_dir_all(&folder).unwrap();
    assert!(systemctl(&["daemon-reload"]).status.success());
}
fn reopens_by_the_timer(lab: &Lab) {
    let home = Home::new(lab, "timer", "serve 80", true).started();
    home.sleep_now();
    closed_by_systemd(&home);
    home.until("open again", 15, || home.listens());
    assert_eq!(home.get("/").start(), 2);
}
fn stays_closed_after_a_stop(lab: &Lab) {
    let home = Home::new(lab, "timerstop", "serve 80", true).started();
    home.sleep_now();
    closed_by_systemd(&home);
    home.done("stop");
    let began = Instant::now();
    while began.elapsed().as_secs() < 13 {
        assert!(!home.listens(), "open {:?} after vm stop", began.elapsed());
        thread::sleep(Duration::from_millis(100));
    }
    home.done("start");
    assert_eq!(home.get("/").start(), 2);
}

/// The next `vm list` closes the address of a service whose folder is gone.
fn orphan_units(lab: &Lab) {
    let home = Home::new(lab, "orphan", "serve 80", true).started();
    home.sleep_now();
    let away = home.path.join("away");
    fs::rename(home.folder(), &away).unwrap();
    assert!(home.listens());
    let list = home.begin(&["vm", "list"]).end();
    assert_eq!(list["data"], serde_json::json!([]), "{list}");
    home.refused("after vm list");
    // The name of its units is in the folder.
    fs::rename(&away, home.folder()).unwrap();
    assert!(home.units().is_empty(), "{:?}", home.units());
}

/// `vm stop` with nothing in the environment but what `command` gives it.
/// `within` is a command that runs it.
fn stop_as_from_su(home: &Home, within: &[&str]) -> serde_json::Value {
    let variables = home.environment().map(|(name, value)| format!("{name}={value}"));
    let id = user().to_string();
    let name = super::home::run("id", &["-un", &id]);
    let name = String::from_utf8(name.stdout).unwrap().trim().to_owned();
    let hamn = format!(
        "env -i PATH=/usr/bin:/bin {} {} --headless vm stop --profile web --yes; true",
        variables.join(" "),
        home.hamn.display()
    );
    let text = sudo(&[within, &["su", &name, "-c", &hamn]].concat());
    let answer = text.lines().last().and_then(|line| serde_json::from_str(line).ok());
    answer.unwrap_or_else(|| panic!("no answer: {text:?}"))
}
/// The folder of the user manager is found by the number of the user.
fn stop_without_variables(lab: &Lab) {
    let home = Home::new(lab, "su", "serve 80", true).started();
    let answer = stop_as_from_su(&home, &[]);
    assert_eq!(answer["ok"], true, "{answer}");
    home.refused("after vm stop");
    home.nothing_is_on("after vm stop");
}
/// It says that it failed, and has stopped nothing by half.
fn stop_without_a_manager(lab: &Lab) {
    let home = Home::new(lab, "sunone", "serve 80", true).started();
    let hidden = "mount -t tmpfs none /run/user && exec \"$@\"";
    let answer = stop_as_from_su(&home, &["unshare", "--mount", "sh", "-c", hidden, "sh"]);
    let error = error(answer);
    assert!(error["message"].as_str().is_some_and(|text| text.contains("systemd")), "{error}");
    assert!(home.listens());
    home.get("/").start();
    home.stopped("after a vm stop that reaches the manager");
}

fn address_in_use(lab: &Lab) {
    let home = Home::new(lab, "inuse", "serve 80", true);
    home.done("apply");
    let other = TcpListener::bind(("127.0.0.1", home.port)).unwrap();
    let error = error(home.vm("start"));
    let text = format!("another program uses 127.0.0.1:{}", home.port);
    assert!(error["message"].as_str().is_some_and(|message| message.contains(&text)), "{error}");
    assert!(home.units().is_empty(), "{:?}", home.units());
    home.nothing_is_on("after a start that failed");
    drop(other);
    home.done("start");
    assert_eq!(home.get("/").start(), 1);
}

/// In place of a `vm apply`, which does not change a service yet.
fn change(home: &Home, from: &str, to: &str) {
    let path = home.folder().join("config.yaml");
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "no {from:?} in {text}");
    fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(&path)
        .unwrap()
        .write_all(text.replace(from, to).as_bytes())
        .unwrap();
}
/// There and back: the units that are written are those of the definition, and
/// nothing of the other address stays.
fn listen_changes(lab: &Lab) {
    let mut home = Home::new(lab, "listen", "serve 80", true).started();
    let ports = [home.port, free_port()];
    for (round, [old, new]) in [ports, [ports[1], ports[0]]].into_iter().enumerate() {
        home.sleep_now();
        change(&home, &format!("127.0.0.1:{old}"), &format!("127.0.0.1:{new}"));
        home.done("start");
        home.refused("the address that was changed");
        home.port = new;
        assert_eq!(home.get("/").start(), round + 2);
        assert_eq!(home.done("status")["address"], format!("127.0.0.1:{new}"));
    }
    home.stopped("after vm stop");
}
/// The units go to the folder that a login reads, and back.
fn at_login_changes(lab: &Lab) {
    let home = Home::new(lab, "login", "serve 80", true);
    // The manager reads the units of its own HOME, which is not that of a scenario.
    fs::create_dir_all(user_units()).unwrap();
    fs::create_dir_all(home.path.join(".config/systemd")).unwrap();
    symlink(user_units(), home.path.join(".config/systemd/user")).unwrap();
    let home = home.started();
    let socket = home.unit("socket");
    let is_in = |folder: std::path::PathBuf| folder.join(&socket).symlink_metadata().is_ok();
    let look = || [is_in(runtime_units()), is_in(user_units()), is_in(user_units().join("sockets.target.wants"))];
    assert_eq!(look(), [true, false, false]);
    for (from, to, there) in [
        ("atLogin: false", "atLogin: true", [false, true, true]),
        ("atLogin: true", "atLogin: false", [true, false, false]),
    ] {
        home.sleep_now();
        change(&home, from, to);
        home.done("start");
        assert_eq!(look(), there, "{to:?}");
        home.get("/").start();
    }
    change(&home, "atLogin: false", "atLogin: true");
    home.done("start");
    home.stopped("after vm stop");
    assert!(home.units().is_empty(), "a login would open it: {:?}", home.units());
}
