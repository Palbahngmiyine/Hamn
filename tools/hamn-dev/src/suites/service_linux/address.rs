//! The address: no connection is lost, and it stays as `vm start` and `vm stop`
//! say, whatever happens to a run.
use super::home::{Got, Home, IDLE, Lab, data, error, free_port, run, runtime_units, served, sudo, systemctl, user, user_units};
use super::kills::hold_the_lock;
use super::proxy::At;
use super::{Scenario, When, scenario};
use std::net::TcpListener;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::time::{Duration, Instant};
use std::{fs, thread};

pub fn scenarios() -> Vec<Scenario> {
    let mut all = vec![
        scenario("e1_queue/fifty_wait_at_a_kill", When::Shared, fifty_wait_at_a_kill),
        scenario("e1_queue/start_replaces_the_run", When::Shared, start_replaces_the_run),
        scenario("e1_queue/start_moves_the_address", When::Shared, start_moves_the_address),
        scenario("e1_queue/start_beside_a_wake", When::Shared, start_beside_a_wake),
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
        scenario("stop_with_another_machine_id", When::Shared, stop_with_another_machine_id),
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
    for part in 1..=PARTS {
        all.push(scenario(format!("e1_queue/two_thousand_at_the_end_{part}"), When::Shared, clients_at_the_end));
        all.push(scenario(format!("e1_queue/hundred_kills_{part}"), When::Shared, clients_at_a_kill));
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

/// Homes among which the numbers of E1 are divided: 1000 connections over TCP
/// and 1000 of another service over the Unix socket while runs end, and 100 runs
/// that are killed.
const PARTS: usize = 5;

/// Clients of both kinds come from the moment when a run is told to end, as
/// systemd does it, until the next one has begun.
fn clients_at_the_end(lab: &Lab) {
    let home = with_a_caller(Home::new(lab, "thousand", "serve 80", true));
    // Moments at which the run that ends, none and the next one was there.
    let (mut tcp, mut unix, mut moments) = (0, 0, [0; 3]);
    for _ in 0..10 {
        // systemd closes the address of a service at its sixth start within 10 s.
        let next = Instant::now() + Duration::from_millis(3500);
        let start = home.get("/").start();
        home.until("ready", 5, || home.state() == "running");
        let of_a_run = || home.processes().into_iter().find(|(_, mode)| mode == "service-run").map(|(pid, _)| pid);
        let old = of_a_run();
        assert_eq!(home.signal("service-run", libc::SIGTERM), 1);
        let (mut clients, mut callers) = (Vec::new(), Vec::new());
        for _ in 0..20 {
            let now = of_a_run();
            moments[if now.is_none() { 1 } else if now == old { 0 } else { 2 }] += 1;
            clients.push(home.client("/"));
            callers.push(home.client_of_the_mesh());
            thread::sleep(Duration::from_millis(50));
        }
        let starts = [served(clients, &format!("TCP, start {start}")), served(callers, &format!("Unix, start {start}"))];
        // The first ones can still get the service that ends.
        assert!(starts.iter().flatten().all(|one| (start..=start + 1).contains(one)), "start {start}: {starts:?}");
        (tcp, unix) = (tcp + starts[0].len(), unix + starts[1].len());
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    eprintln!("   served: {tcp} over TCP and {unix} over Unix sockets, while the old run was there {}, none {} and the next {} times", moments[0], moments[1], moments[2]);
    assert_eq!((tcp, unix), (200, 200));
}

/// Both clients have no answer when the run is killed, and the next one has it.
fn clients_at_a_kill(lab: &Lab) {
    let home = with_a_caller(Home::behind_proxy(lab, "kills", "serve 80", true));
    let (mut kills, mut answers) = (0, 0);
    for round in 0..20 {
        let next = Instant::now() + Duration::from_millis(4500);
        home.sleep_now();
        let hold = home.proxy().hold(1 + round % 12, At::Request, "");
        let clients = [home.client("/"), home.client_of_the_mesh()];
        let line = hold.reached(|| clients.iter().any(|client| client.is_finished())).expect("a request of the wake");
        // The second one can have come after the wake had begun.
        thread::sleep(Duration::from_millis(100));
        home.kill_the_run();
        assert!(!clients.iter().any(|client| client.is_finished()), "{line}: a client did not wait");
        drop(hold);
        kills += 1;
        answers += served(clients, &line).len();
        thread::sleep(next.saturating_duration_since(Instant::now()));
    }
    eprintln!("   {kills} kills, {answers} clients that waited at one and were served, one of each kind");
    assert_eq!((kills, answers), (20, 40));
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

/// How many resident processes there are, and whether systemd has units.
fn opened(home: &Home) -> (usize, bool) {
    (home.processes().iter().filter(|(_, mode)| mode == "service-host").count(), !home.units().is_empty())
}
/// Started as on a computer without systemd, and asleep since.
fn asleep_in_the_process(home: &Home) {
    let answer = without_systemd(home, "start");
    assert_eq!(answer["ok"], true, "{answer}");
    home.until("asleep", IDLE + 20, || home.left_on().is_empty() && home.state() == "asleep");
    assert_eq!(opened(home), (1, false));
}
/// The resident process opened the address, and the next `vm start` finds systemd.
/// A service that runs or is being woken keeps its opener, and all who wait for it
/// are served. One that sleeps gets the other opener.
fn start_moves_the_address(lab: &Lab) {
    let home = Home::behind_proxy(lab, "moves", "serve 80", true);
    home.done("apply");
    let answer = without_systemd(&home, "start");
    assert_eq!(answer["ok"], true, "{answer}");
    assert_eq!((home.get("/").start(), opened(&home)), (1, (1, false)));
    home.done("start");
    assert_eq!((home.get("/").start(), opened(&home)), (1, (1, false)), "one that runs was moved");

    home.stopped("after vm stop");

    for nth in [1, 6, 12] {
        asleep_in_the_process(&home);
        let hold = home.proxy().hold(nth, At::Request, "");
        let clients = [home.client("/"), home.client("/wait/20")];
        let line = hold.reached(|| clients.iter().all(|client| client.is_finished())).expect("a request of the wake");
        let start = home.begin_vm("start");
        thread::sleep(Duration::from_millis(500));
        drop(hold);
        let answer = start.end();
        assert_eq!(answer["ok"], true, "{line}: {answer}");
        served(clients, &line);
        assert_eq!(opened(&home), (1, false), "{line}: one that was being woken was moved");
        eprintln!("   both who waited at {line} were served");
        home.until("asleep", IDLE + 20, || home.left_on().is_empty() && home.state() == "asleep");
        home.done("start");
        home.get("/").start();
        assert_eq!(opened(&home), (0, true), "both have it: {:?} {:?}", home.processes(), home.units());
        home.stopped("after vm stop");
        assert!(home.units().is_empty(), "{:?}", home.units());
    }
}

/// It slept when `vm start` chose systemd and gave it the service `db`, and a client
/// woke it before that start had the lock. The client is served, and both stay
/// with the opener of `web`.
fn start_beside_a_wake(lab: &Lab) {
    let home = Home::new(lab, "wakes", "serve 80", true);
    home.define("db", "serve 80", true, "");
    home.done_of("db", "apply");
    home.define("web", "serve 80", true, "  connects: [db]\n");
    home.done("apply");
    asleep_in_the_process(&home);
    let lock = hold_the_lock(&home);
    let mut start = home.begin_vm("start");
    home.until("db with systemd", 20, || !home.units().is_empty());
    let client = home.client("/");
    home.until("starting", 20, || home.state() == "starting");
    assert!(!client.is_finished() && !start.is_over(), "one did not wait for the lock");
    drop(lock);
    let answer = start.end();
    served([client], &answer.to_string());
    data(answer);
    assert_eq!(opened(&home), (1, false), "{:?} {:?}", home.processes(), home.units());
    assert_eq!(home.done_of("db", "status")["state"], "asleep");
    home.stopped_with("db", "at the end");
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

/// All of them wait in the queue of the socket until the service is ready, and
/// get an answer then. A service has places for 200 connections: who finds none
/// is told to come again, or is reset while 128 are being told. Who does come
/// again is served, so that nobody goes without an answer of the service.
fn four_hundred_at_a_wake(lab: &Lab) {
    let home = Home::behind_proxy(lab, "many", "serve 80", true).started();
    home.sleep_now();
    let hold = home.proxy().hold(1, At::Request, "");
    let clients: Vec<_> = (0..400).map(|_| home.client("/")).collect();
    hold.reached(|| clients.iter().all(|client| client.is_finished())).expect("a request");
    thread::sleep(Duration::from_secs(1));
    assert!(!clients.iter().any(|client| client.is_finished()), "one was not left to wait for the wake");
    drop(hold);
    let got: Vec<Got> = clients.into_iter().map(|client| client.join().unwrap()).collect();
    let count = |wanted: Got| got.iter().filter(|got| **got == wanted).count();
    let (answered, told) = (count(Got::Answer(200, "start 2".into())), count(Got::Answer(503, "busy".into())));
    let reset = got.iter().filter(|got| matches!(got, Got::Cut(why) if why.contains("reset"))).count();
    let all_are_told = answered + told + reset == 400 && (reset == 0 || told >= 128);
    eprintln!("   of 400 clients {answered} were served, {told} were told to come again, {reset} were reset");
    assert!(answered >= 200 && all_are_told, "{answered}, {told} and {reset} of {got:?}");
    let mut left = 400 - answered;
    for round in 1.. {
        let clients: Vec<_> = (0..left).map(|_| home.client("/")).collect();
        let got = clients.into_iter().map(|client| client.join().unwrap());
        left = got.filter(|got| *got != Got::Answer(200, "start 2".into())).count();
        eprintln!("   {left} are left after they came again {round} times");
        if left == 0 {
            break;
        }
        assert!(round < 5, "{left} clients have no answer");
        thread::sleep(Duration::from_secs(1));
    }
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
    if script.is_none() {
        waits_between_attempts(&home);
    }
    fs::rename(&away, &home.hamn).unwrap();
    assert_eq!(client.join().unwrap().start(), 2);
    assert_eq!(home.socket(), socket);
}

/// systemd cannot run the program, neither for the service nor for the clean-up
/// after it, and the second `ExecStopPost` waits for 3 s all the same. By the
/// monotonic times of the journal at which the service failed to start.
fn waits_between_attempts(home: &Home) {
    let unit = format!("--user-unit={}", home.unit("service"));
    let output = run("journalctl", &["--user", "--no-pager", "--quiet", "--output=json", "--since=-30s", &unit]);
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let entries = text.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).expect("JSON"));
    let failed = entries.filter(|entry| {
        entry["MESSAGE"].as_str().is_some_and(|message| message.contains("Main process exited") && message.contains("203/EXEC"))
    });
    let times: Vec<u64> = failed.map(|entry| entry["__MONOTONIC_TIMESTAMP"].as_str().unwrap().parse().unwrap()).collect();
    let waits: Vec<f64> = times.windows(2).map(|pair| (pair[1] - pair[0]) as f64 / 1e6).collect();
    eprintln!("   seconds between two attempts without the program: {waits:.2?}");
    assert!(waits.len() >= 4 && waits.iter().all(|wait| (3.0..5.0).contains(wait)), "{waits:?} in {text}");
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

fn stop_as_from_su(home: &Home, within: &[&str]) -> serde_json::Value {
    as_from_su(home, "stop", within)
}
/// systemd is there, and this command does not see it: nor does the process that
/// it starts.
fn without_systemd(home: &Home, operation: &str) -> serde_json::Value {
    as_from_su(home, operation, &["unshare", "--mount", "sh", "-c", "mount -t tmpfs none /run/systemd && exec \"$@\"", "sh"])
}
/// `vm OPERATION` with nothing in the environment but what `command` gives it.
/// `within` is a command that runs it.
fn as_from_su(home: &Home, operation: &str, within: &[&str]) -> serde_json::Value {
    let variables = home.environment().map(|(name, value)| format!("{name}={value}"));
    let id = user().to_string();
    let name = super::home::run("id", &["-un", &id]);
    let name = String::from_utf8(name.stdout).unwrap().trim().to_owned();
    let hamn = format!(
        "env -i PATH=/usr/bin:/bin {} {} --headless vm {operation} --profile web --yes; true",
        variables.join(" "),
        home.hamn.display()
    );
    let text = sudo(&[within, &["su", &name, "-c", &hamn]].concat());
    let answer = serde_json::from_str(&text).ok();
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

/// The names of everything in the engine have a hash with the machine-id in it.
/// With another one nothing can be confirmed: the address is closed, the command
/// fails and says both hashes, and all that was recorded stays for the next one.
fn stop_with_another_machine_id(lab: &Lab) {
    let home = Home::new(lab, "machine", "serve 80", true).started();
    home.get("/keep/a").start();
    let (hash, container, file) = (home.hash().unwrap(), home.container(), home.path.join("machine-id"));
    let records = || ["config.yaml", "service-engine.json"].map(|name| fs::read_to_string(home.folder().join(name)).unwrap());
    let before = records();
    fs::write(&file, "0123456789abcdef0123456789abcdef\n").unwrap();
    let file = file.display().to_string();
    let bound = "mount --bind \"$1\" /etc/machine-id && shift && exec \"$@\"";
    let error = error(stop_as_from_su(&home, &["unshare", "--mount", "sh", "-c", bound, "sh", &file]));
    let message = error["message"].as_str().expect("a message");
    eprintln!("   {error}");
    assert!(message.contains(&hash) && message.contains("address is closed"), "{error}");
    home.refused("after a vm stop that failed");
    assert_eq!((records(), home.container().id), (before, container.id));
    home.stopped("with the machine-id of before");
    home.done("start");
    assert_eq!(home.get("/kept"), Got::Answer(200, "a".into()));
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
fn change(home: &Home, from: &str, to: &str) {
    home.edit(from, to);
    data(home.begin_apply(&["--start"]).end());
}
/// There and back: the units that are written are those of the definition, and
/// nothing of the other address stays.
fn listen_changes(lab: &Lab) {
    let mut home = Home::new(lab, "listen", "serve 80", true).started();
    let ports = [home.port, free_port()];
    for (round, [old, new]) in [ports, [ports[1], ports[0]]].into_iter().enumerate() {
        home.sleep_now();
        change(&home, &format!("127.0.0.1:{old}"), &format!("127.0.0.1:{new}"));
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
    home.define("web", "serve 80", true, "  atLogin: false\n");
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
        assert_eq!(look(), there, "{to:?}");
        home.get("/").start();
    }
    change(&home, "atLogin: false", "atLogin: true");
    home.stopped("after vm stop");
    assert!(home.units().is_empty(), "a login would open it: {:?}", home.units());
}
