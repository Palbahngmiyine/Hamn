//! A process of Hamn ends in the middle of what it does. `kill_at_each_step`
//! goes through every request that it sends to the engine, once before the engine
//! has it and once before Hamn has the answer.
use super::home::{Begun, DATA, Got, Home, Lab, error};
use super::proxy::At;
use super::{Scenario, When, scenario};
use std::ops::RangeInclusive;
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::{fs, thread};

pub fn scenarios() -> Vec<Scenario> {
    let mut all = vec![
        scenario("killed_run_is_cleaned/with_an_open_client", When::Shared, killed_with_an_open_client),
        scenario("killed_run_is_cleaned/nobody_asks", When::Shared, killed_and_nobody_asks),
        scenario("killed_run_is_cleaned/before_it_has_the_lock", When::Shared, killed_before_it_has_the_lock),
        scenario("stop_while_cleaning/stop", When::Shared, stop_while_cleaning),
        scenario("stop_while_cleaning/start", When::Shared, start_while_cleaning),
        scenario("helper_killed/inner", When::Shared, |lab| helper_killed(lab, "inner")),
        scenario("helper_killed/outer", When::Shared, |lab| helper_killed(lab, "outer")),
        scenario("cancelled_start_and_the_next", When::Shared, cancelled_start_and_the_next),
    ];
    /// What is killed or stopped at a request; how many requests it has at least,
    /// so that a lane that holds nothing is seen, and how many are enough, since
    /// a clean-up asks the same again until some time has passed; and among how
    /// many homes they are divided.
    type Step<'a> = (&'a str, RangeInclusive<usize>, usize, &'a [At], fn(&Lab, &mut Lane));
    const ALL: usize = 99;
    let both = [At::Request, At::Answer];
    let steps: [Step; 16] = [
        ("wake", 15..=ALL, 2, &both, wake_is_killed),
        ("wake_then_stop", 15..=ALL, 2, &both, |lab, lane| wake_is_killed_then_stop(lab, lane, false)),
        ("wake_with_check_then_stop", 25..=ALL, 4, &both, |lab, lane| wake_is_killed_then_stop(lab, lane, true)),
        ("sleep", 5..=40, 4, &both, sleep_is_killed),
        ("apply", 15..=ALL, 2, &both, apply_is_killed),
        ("change", 15..=ALL, 2, &both, change_is_killed),
        ("replacement_cancelled", 25..=249, 8, &both, replacement_is_cancelled),
        ("reset", 15..=ALL, 2, &both, reset_is_killed),
        ("delete", 5..=ALL, 2, &both, |lab, lane| delete_is_killed(lab, lane, "delete")),
        ("purge", 5..=ALL, 2, &both, |lab, lane| delete_is_killed(lab, lane, "delete --purge")),
        ("start", 15..=ALL, 2, &both[..1], start_is_killed),
        ("first_start", 25..=ALL, 4, &both, first_start_is_killed),
        ("stop", 5..=ALL, 2, &both, stop_is_killed),
        ("stop_in_the_wake", 15..=ALL, 2, &both[..1], stop_in_the_wake),
        ("stop_in_the_start", 15..=ALL, 2, &both[..1], stop_in_the_start),
        ("start_in_the_stop", 5..=40, 2, &both[..1], start_in_the_stop),
    ];
    for (name, count, lanes, sides, step) in steps {
        let (least, most) = (*count.start(), *count.end());
        for (at, first) in sides.iter().flat_map(|at| (1..=lanes).map(|first| (*at, first))) {
            let title = format!("kill_at_each_step/{name}_{at:?}_{first}").to_lowercase();
            all.push(scenario(title, When::Shared, move |lab| {
                let mut lane = Lane { at, next: first, lanes, most, last: 0 };
                step(lab, &mut lane);
                assert!(lane.last + lanes > least, "only {} requests were held", lane.last);
            }));
        }
    }
    all
}

/// Every request whose number is `lanes` more than the last one.
struct Lane {
    at: At,
    next: usize,
    lanes: usize,
    most: usize,
    last: usize,
}
impl Lane {
    /// `step` gets the number of a request and gives its first line, or `None`
    /// when there is no such request.
    fn go(&mut self, mut step: impl FnMut(usize, At) -> Option<String>) {
        while self.next <= self.most {
            let began = Instant::now();
            let Some(line) = step(self.next, self.at) else { return };
            eprintln!("   {:?} {:2} {:4.1}s {line}", self.at, self.next, began.elapsed().as_secs_f64());
            self.last = self.next;
            self.next += self.lanes;
        }
    }
}
/// What was sent before a kill reaches the engine while the next one cleans.
const LATE: Duration = Duration::from_millis(300);

fn asleep_behind_proxy<'a>(lab: &'a Lab, label: &str) -> Home<'a> {
    let home = Home::behind_proxy(lab, label, "serve 80", true).started();
    home.sleep_now();
    home
}
/// It is served, unless the run was ready: then it had taken the connection.
fn is_served(got: &Got, line: &str) {
    assert!(matches!(got, Got::Answer(200, _)) || line.contains("/wait"), "{line}: the client got {got:?}");
}

fn wake_is_killed(lab: &Lab, lane: &mut Lane) {
    let home = asleep_behind_proxy(lab, "wake");
    lane.go(|nth, at| {
        let hold = home.proxy().hold(nth, at, "");
        let client = home.client("/");
        let line = hold.reached(|| client.is_finished())?;
        home.kill_the_run();
        thread::sleep(LATE);
        drop(hold);
        is_served(&client.join().unwrap(), &line);
        home.get("/").start();
        assert_eq!(home.state(), "running", "{line}");
        home.sleep_now();
        home.nothing_is_on(&line);
        Some(line)
    });
    home.stopped("at the end");
}

/// `checks`: each wake tries whether other containers are kept out of the
/// network, which one does only under other conditions than those of the last
/// time.
fn wake_is_killed_then_stop(lab: &Lab, lane: &mut Lane, checks: bool) {
    let home = asleep_behind_proxy(lab, if checks { "checkstop" } else { "wakestop" });
    let networks = home.networks();
    assert_eq!(networks.len(), 1, "{networks:?}");
    let mut in_the_check = 0;
    lane.go(|nth, at| {
        if checks {
            home.isolation_is_old();
        }
        let hold = home.proxy().hold(nth, at, "");
        let client = home.client("/");
        let line = hold.reached(|| client.is_finished())?;
        let probes = home.probes();
        in_the_check += usize::from(!probes.is_empty());
        home.kill_the_run();
        let stop = home.begin_vm("stop");
        thread::sleep(LATE);
        drop(hold);
        let answer = stop.end();
        assert_eq!(answer["ok"], true, "{line}: {answer}");
        client.join().unwrap();
        home.refused(&line);
        // Of a helper not even one that never ran is left.
        home.nothing_is_on(&line);
        assert_eq!(home.networks(), networks, "{line}");
        home.done("start");
        home.get("/").start();
        home.sleep_now();
        Some(format!("{line} {:?}", probes.iter().map(|probe| (&probe.name, &probe.state)).collect::<Vec<_>>()))
    });
    assert_eq!(in_the_check > 0, checks, "{in_the_check} kills in the check");
}

fn sleep_is_killed(lab: &Lab, lane: &mut Lane) {
    let home = asleep_behind_proxy(lab, "sleep");
    lane.go(|nth, at| {
        home.get("/").start();
        // The last requests of the wake come after its answer.
        thread::sleep(Duration::from_secs(1));
        let hold = home.proxy().hold(nth, at, "");
        let line = hold.reached(|| home.is_asleep())?;
        // The last ones are of the clean-up that systemd runs after every end.
        let killed = home.signal_each(&["service-run", "service-clean"], libc::SIGKILL);
        assert_eq!(killed, 1, "{line}");
        thread::sleep(LATE);
        drop(hold);
        home.until("asleep after a kill", 30, || home.is_asleep());
        home.nothing_is_on(&line);
        Some(line)
    });
    home.get("/").start();
}

/// Kills a command at a request.
fn kill_command(home: &Home, operation: &str, nth: usize, at: At) -> Option<String> {
    let hold = home.proxy().hold(nth, at, "");
    let mut command = home.begin_vm(operation);
    let Some(line) = hold.reached(|| command.is_over()) else {
        let answer = command.end();
        assert_eq!(answer["ok"], true, "{answer}");
        return None;
    };
    command.kill();
    thread::sleep(LATE);
    Some(line)
}

fn apply_is_killed(lab: &Lab, lane: &mut Lane) {
    lane.go(|nth, at| {
        let home = Home::behind_proxy(lab, "apply", "serve 80", true);
        home.define("web", "serve 80", true, DATA);
        let line = kill_command(&home, "apply", nth, at)?;
        let home = home.started();
        assert_eq!(home.volumes().len(), 1, "{line}");
        // Nothing of the first attempt is left beside.
        home.container();
        let networks = home.engine.labelled("/networks?", &home.hash().expect("a registered service"));
        assert_eq!(networks.len(), 1, "{line}: {networks:?}");
        home.stopped(&line);
        Some(line)
    });
}

/// On, with data that the next kill may not take. One word more in it for each.
fn with_data<'a>(lab: &'a Lab, label: &str) -> Home<'a> {
    let home = Home::behind_proxy(lab, label, "serve 80", true);
    home.define("web", "serve 80", true, DATA);
    let home = home.started();
    home.get("/store/a").start();
    home
}
fn has_its_data(home: &Home, line: &str) {
    home.done("start");
    assert_eq!(home.get("/stored"), Got::Answer(200, "a".into()), "{line}");
    assert_eq!(home.volumes().len(), 1, "{line}");
    home.container();
}

fn change_is_killed(lab: &Lab, lane: &mut Lane) {
    let home = with_data(lab, "change");
    lane.go(|nth, at| {
        home.done("stop");
        home.define("web", "serve 80", true, &format!("{DATA}  env: {{A: \"{nth}\"}}\n"));
        let line = kill_command(&home, "apply", nth, at)?;
        home.done("apply");
        has_its_data(&home, &line);
        Some(line)
    });
    has_its_data(&home, "at the end");
}

/// Ctrl-C at each request of a `vm apply --start` with another container: one of
/// the two versions is there as a whole, and nothing of the other one.
fn replacement_is_cancelled(lab: &Lab, lane: &mut Lane) {
    let variable = |value: &str| format!("  env: {{LX_VALUE: {value}}}\n");
    let home = Home::behind_proxy(lab, "ctrlc", "serve 80", true);
    home.define("web", "serve 80", true, &variable("v0"));
    let home = home.started();
    let mut present = "v0".to_owned();
    let (mut back, mut forward, mut is_through) = (0, 0, false);
    lane.go(|nth, at| {
        home.get("/keep/a").start();
        let (container, kept) = (home.container().id, home.get("/kept"));
        let next = format!("v{nth}");
        home.define("web", "serve 80", true, &variable(&next));
        let hold = home.proxy().hold(nth, at, "");
        let mut apply = home.begin_apply(&["--start"]);
        let Some(line) = hold.reached(|| apply.is_over()) else {
            let answer = apply.end();
            assert_eq!(answer["ok"], true, "{answer}");
            is_through = true;
            return None;
        };
        apply.interrupt();
        thread::sleep(LATE);
        drop(hold);
        let answer = apply.end();
        let what = if answer["ok"] == true {
            assert_ne!(home.container().id, container, "{line}");
            forward += 1;
            present = next;
            "is there".to_owned()
        } else {
            let failure = error(answer);
            assert_eq!(failure["code"], "cancelled", "{line}: {failure}");
            assert_eq!(home.container().id, container, "{line}: {failure}");
            assert_eq!(home.get("/kept"), kept, "{line}: {failure}");
            back += 1;
            failure["message"].as_str().expect("a message").to_owned()
        };
        assert_eq!(home.get("/env/LX_VALUE"), Got::Answer(200, present.clone()), "{line}: {what}");
        assert!(!home.folder().join("service-replacement.json").exists(), "{line}: a replacement is left");
        assert!(home.probes().is_empty() && home.networks().len() == 1, "{line}: {:?}", home.containers());
        Some(format!("{line}: {what}"))
    });
    eprintln!("   {back} went back, {forward} forward");
    assert!(back > 0 && is_through, "it has more requests than were held");
    home.stopped("at the end");
}

fn reset_is_killed(lab: &Lab, lane: &mut Lane) {
    let home = with_data(lab, "reset");
    lane.go(|nth, at| {
        let line = kill_command(&home, "reset", nth, at)?;
        home.done("reset");
        has_its_data(&home, &line);
        assert_eq!(home.get("/").start(), 1, "{line}");
        Some(line)
    });
    has_its_data(&home, "at the end");
}

/// The same command again ends what the killed one began.
fn delete_is_killed(lab: &Lab, lane: &mut Lane, operation: &str) {
    let home = with_data(lab, if operation == "delete" { "delete" } else { "purge" });
    let hash = home.hash().expect("a registered service");
    let mut empty = home.engine.nameless_empty_images();
    lane.go(|nth, at| {
        let line = kill_command(&home, operation, nth, at)?;
        home.done(operation);
        let left = home.engine.nameless_empty_images();
        let new: Vec<_> = left.difference(&empty).collect();
        assert!(new.is_empty(), "{line}: images without a name or a file are left, of this lane or of one beside it: {new:?}");
        empty = left;
        home.refused(&line);
        assert!(home.engine.containers(&hash).is_empty() && home.engine.tags(&hash).is_empty(), "{line}");
        assert!(home.engine.labelled("/networks?", &hash).is_empty(), "{line}");
        let volumes = home.engine.labelled("/volumes?", &hash).len();
        assert_eq!(volumes, usize::from(operation == "delete"), "{line}");
        home.done("apply");
        home.done("start");
        if operation != "delete" {
            home.get("/store/a").start();
        }
        has_its_data(&home, &line);
        Some(line)
    });
}

fn start_is_killed(lab: &Lab, lane: &mut Lane) {
    lane.go(|nth, at| {
        let home = Home::behind_proxy(lab, "start", "serve 80", true);
        home.done("apply");
        let line = kill_command(&home, "start", nth, at)?;
        // Its last step may not have come, and then the address is closed.
        if home.get("/") == Got::Refused {
            home.done("start");
        }
        home.get("/").start();
        home.sleep_now();
        home.get("/").start();
        home.stopped(&line);
        Some(line)
    });
}

/// The run is killed, and not the command that waits for it. Only the first start
/// of a service tries whether other containers are kept out of its network, with
/// containers that no other lane sees.
fn first_start_is_killed(lab: &Lab, lane: &mut Lane) {
    lane.go(|nth, at| {
        let home = Home::behind_proxy(lab, "first", "serve 80", true);
        home.done("apply");
        let hold = home.proxy().hold(nth, at, "");
        let mut start = home.begin_vm("start");
        let line = hold.reached(|| start.is_over())?;
        home.kill_the_run();
        thread::sleep(LATE);
        drop(hold);
        // It fails, unless the run had answered before.
        let answer = start.end();
        assert!(answer["ok"] == false || answer["data"]["lastResult"]["result"] == "ready", "{line}: {answer}");
        home.done("start");
        let checks: Vec<_> = home.containers().into_iter().filter(|container| container.name.contains(".probe-")).collect();
        assert!(checks.is_empty(), "{line}: {checks:?}");
        home.get("/").start();
        home.stopped(&line);
        Some(line)
    });
}

fn stop_is_killed(lab: &Lab, lane: &mut Lane) {
    let home = Home::behind_proxy(lab, "stop", "serve 80", true);
    home.done("apply");
    lane.go(|nth, at| {
        home.done("start");
        home.get("/").start();
        thread::sleep(Duration::from_secs(1));
        let line = kill_command(&home, "stop", nth, at)?;
        home.stopped(&line);
        Some(line)
    });
}

fn stop_in_the_wake(lab: &Lab, lane: &mut Lane) {
    let home = asleep_behind_proxy(lab, "stopwake");
    lane.go(|nth, at| {
        let hold = home.proxy().hold(nth, at, "");
        let client = home.client("/");
        let line = hold.reached(|| client.is_finished())?;
        let stop = home.begin_vm("stop");
        thread::sleep(Duration::from_millis(700));
        drop(hold);
        let answer = stop.end();
        assert_eq!(answer["ok"], true, "{line}: {answer}");
        client.join().unwrap();
        home.refused(&line);
        home.nothing_is_on(&line);
        assert_eq!(home.state(), "stopped", "{line}");
        home.done("start");
        home.get("/").start();
        home.sleep_now();
        Some(line)
    });
}

/// Off afterwards, whichever of them was first; and the start says that it was
/// stopped, or that the service had answered before.
fn stopped_or_ready(start: Begun, line: &str) {
    let answer = start.end();
    if answer["ok"] == true {
        assert_eq!(answer["data"]["lastResult"]["result"], "ready", "{line}: {answer}");
    } else {
        let failure = error(answer);
        assert_eq!(failure["code"], "operationFailed", "{line}: {failure}");
        assert!(failure["message"].as_str().unwrap().contains("another command stopped service"), "{line}: {failure}");
    }
}

fn stop_in_the_start(lab: &Lab, lane: &mut Lane) {
    let home = Home::behind_proxy(lab, "stopstart", "serve 80", true);
    home.done("apply");
    lane.go(|nth, at| {
        let hold = home.proxy().hold(nth, at, "");
        let mut start = home.begin_vm("start");
        let Some(line) = hold.reached(|| start.is_over()) else {
            start.end();
            return None;
        };
        let stop = home.begin_vm("stop");
        thread::sleep(Duration::from_millis(700));
        drop(hold);
        let answer = stop.end();
        assert_eq!(answer["ok"], true, "{line}: {answer}");
        stopped_or_ready(start, &line);
        home.refused(&line);
        home.nothing_is_on(&line);
        Some(line)
    });
}

/// The stop has begun, so either it ends the start too, or the start comes after
/// it.
fn start_in_the_stop(lab: &Lab, lane: &mut Lane) {
    let home = Home::behind_proxy(lab, "startstop", "serve 80", true);
    home.done("apply");
    lane.go(|nth, at| {
        home.done("start");
        home.get("/").start();
        thread::sleep(Duration::from_secs(1));
        let hold = home.proxy().hold(nth, at, "");
        let mut stop = home.begin_vm("stop");
        let Some(line) = hold.reached(|| stop.is_over()) else {
            stop.end();
            return None;
        };
        let start = home.begin_vm("start");
        thread::sleep(Duration::from_millis(700));
        drop(hold);
        let answer = stop.end();
        assert_eq!(answer["ok"], true, "{line}: {answer}");
        let answer = start.end();
        if answer["ok"] == true && home.listens() {
            home.get("/").start();
        } else {
            home.refused(&line);
            home.nothing_is_on(&line);
        }
        home.stopped(&line);
        Some(line)
    });
}

/// The second one waits for the first, which is cancelled then, and does not end
/// with it. Nor does a cancelled one keep the one after it from starting.
fn cancelled_start_and_the_next(lab: &Lab) {
    let home = Home::behind_proxy(lab, "nextstart", "serve 80", true);
    home.done("apply");
    let interrupted = |start: Begun, line: &str| {
        let failure = error(start.end());
        assert_eq!(failure["code"], "cancelled", "{line}: {failure}");
    };
    for (nth, overlaps) in [1, 6, 11, 16].into_iter().flat_map(|nth| [(nth, true), (nth, false)]) {
        let hold = home.proxy().hold(nth, At::Request, "");
        let mut first = home.begin_vm("start");
        let line = hold.reached(|| first.is_over()).expect("a request of the start");
        let line = format!("{nth} {line}, {}", if overlaps { "beside the next" } else { "before the next" });
        let next = if overlaps {
            let next = home.begin_vm("start");
            thread::sleep(Duration::from_millis(700));
            first.interrupt();
            thread::sleep(LATE);
            drop(hold);
            interrupted(first, &line);
            next
        } else {
            first.interrupt();
            thread::sleep(LATE);
            drop(hold);
            interrupted(first, &line);
            home.begin_vm("start")
        };
        let answer = next.end();
        assert_eq!(answer["ok"], true, "{line}: {answer}");
        home.get("/").start();
        assert_eq!(home.state(), "running", "{line}");
        home.stopped(&line);
        eprintln!("   {line}");
    }
}

fn killed_with_an_open_client(lab: &Lab) {
    let home = Home::new(lab, "killed", "serve 80", true).started();
    let client = home.client("/wait/20");
    home.until("the client is counted", 10, || home.done("status")["openConnections"] == 1);
    home.kill_the_run();
    let got = client.join().unwrap();
    assert!(matches!(got, Got::Cut(_)), "{got:?}");
    assert_eq!(home.get("/").start(), 2);
    let log = fs::read_to_string(home.folder().join("logs/service.log")).expect("a log");
    let note = "hamn: output was not received while Hamn was not running";
    let order = ["listening, start 1", note, "listening, start 2"].map(|text| log.find(text));
    assert!(order[0].is_some() && order.is_sorted(), "{log}");
}

fn killed_and_nobody_asks(lab: &Lab) {
    let home = Home::new(lab, "nobody", "serve 80", true).started();
    home.kill_the_run();
    home.until("asleep after a kill", 40, || home.is_asleep());
    home.nothing_is_on("after a kill");
    assert_eq!(home.state(), "asleep");
}

/// The lock that a wake waits for first, as `vm stop` holds it.
pub fn hold_the_lock(home: &Home) -> fs::File {
    let path: PathBuf = home.path.join(".hamn/.locks/web.lock");
    let file = fs::File::open(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    // SAFETY: the file is open until the caller drops it.
    assert_eq!(unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }, 0, "somebody has the lock");
    file
}
fn killed_before_it_has_the_lock(lab: &Lab) {
    let home = Home::new(lab, "lock", "serve 80", true).started();
    home.sleep_now();
    let lock = hold_the_lock(&home);
    let client = home.client("/");
    home.until("a run", 10, || home.processes().iter().any(|(_, mode)| mode == "service-run"));
    thread::sleep(Duration::from_millis(500));
    assert!(home.left_on().is_empty(), "it did not wait for the lock");
    home.kill_the_run();
    thread::sleep(Duration::from_millis(500));
    drop(lock);
    assert_eq!(client.join().unwrap().start(), 2);
}

/// The clean-up after a kill needs all of its 10 s for this service.
fn cleaning_for_long<'a>(lab: &'a Lab, label: &str) -> (Home<'a>, Instant) {
    let home = Home::new(lab, label, "stubborn 80", true).started();
    home.kill_the_run();
    let killed = Instant::now();
    home.until("cleaning", 5, || home.is_cleaning());
    (home, killed)
}
/// The engine gave the service its whole time and killed it then.
fn had_its_grace(home: &Home, killed: Instant) {
    let state = home.engine.get(&format!("/containers/{}/json", home.container().id)).expect("a container");
    assert_eq!(state["State"]["ExitCode"], 137, "{}", state["State"]);
    assert!((9..20).contains(&killed.elapsed().as_secs()), "off after {:?}", killed.elapsed());
}
fn stop_while_cleaning(lab: &Lab) {
    let (home, killed) = cleaning_for_long(lab, "cleanstop");
    home.done("stop");
    had_its_grace(&home, killed);
    assert!(killed.elapsed().as_secs() < 20, "after {:?}", killed.elapsed());
    home.refused("after vm stop");
    home.nothing_is_on("after vm stop");
}
fn start_while_cleaning(lab: &Lab) {
    let (home, killed) = cleaning_for_long(lab, "cleanstart");
    home.done("start");
    assert!((9..30).contains(&killed.elapsed().as_secs()), "after {:?}", killed.elapsed());
    assert_eq!(home.get("/").start(), 2);
}

/// No helper is replaced alone: the service is turned off, and the next client
/// wakes all of it.
fn helper_killed(lab: &Lab, role: &str) {
    let home = Home::new(lab, role, "serve 80", true);
    // Without a target there is no outer helper.
    home.define("target", "serve 80", true, "");
    home.done_of("target", "apply");
    home.done_of("target", "start");
    home.until("asleep", 30, || home.left_on().is_empty());
    home.define("web", "serve 80", true, "  connects: [target]\n");
    let home = home.started();
    let client = home.client("/wait/20");
    home.until("the client is counted", 10, || home.done("status")["openConnections"] == 1);
    let end = format!(".{role}");
    let helper = home.containers().into_iter().find(|container| container.name.ends_with(&end));
    let helper = helper.unwrap_or_else(|| panic!("no helper {role}: {:?}", home.containers()));
    home.engine.change("POST", &format!("/containers/{}/kill", helper.id));
    let got = client.join().unwrap();
    assert!(matches!(got, Got::Cut(_)), "{got:?}");
    home.until("off", 30, || home.is_asleep());
    home.nothing_is_on("after the end of a helper");
    assert_eq!(home.get("/").start(), 2);
}
