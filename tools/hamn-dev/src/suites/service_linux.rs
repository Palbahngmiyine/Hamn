//! `hamn-dev test service-linux`: services in the Docker engine and with the
//! systemd of this computer, by the commands of Hamn and by clients of the
//! address. For Linux, with a user manager, an engine that this user can ask and
//! `sudo` without a password; some scenarios say for what.
//!
//! Every scenario has a HOME below `~/.hamn-lx`, so nothing of it has the name
//! of anything else, and removes it by its hash. `HAMN_LX_WORKERS` scenarios run
//! side by side (8). Those that disturb the whole computer need
//! `HAMN_LX_DISPOSABLE=1` and are named as not run without it.
mod address;
pub mod app;
mod beside;
mod damaged;
mod disposable;
pub mod dockerfile;
mod engine;
mod helpers;
mod home;
mod kills;
mod output;
mod paths;
mod proxy;
mod registration;
mod replace;
mod together;

use engine::Engine;
use home::{Home, Lab};
use serde_json::json;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use std::{env, fs};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum When {
    /// Beside others.
    Shared,
    /// It uses so much of the computer that others would fail for it.
    Alone,
    /// It restarts the engine, logs out, uses up processes or reboots.
    Disposable,
}

struct Scenario {
    /// The part before `/` is the name in the plan of the checks.
    name: String,
    when: When,
    run: Box<dyn Fn(&Lab) + Send + Sync>,
}
fn scenario(name: impl Into<String>, when: When, run: impl Fn(&Lab) + Send + Sync + 'static) -> Scenario {
    Scenario { name: name.into(), when, run: Box::new(run) }
}

pub fn main(filters: &[String]) -> ExitCode {
    let all = [
        paths::scenarios(),
        together::scenarios(),
        kills::scenarios(),
        helpers::scenarios(),
        address::scenarios(),
        output::scenarios(),
        replace::scenarios(),
        beside::scenarios(),
        damaged::scenarios(),
        registration::scenarios(),
        dockerfile::scenarios(),
        disposable::scenarios(),
    ];
    let mut chosen: Vec<Scenario> = all.into_iter().flatten().collect();
    if filters == ["--list"] {
        chosen.iter().for_each(|scenario| println!("{} ({:?})", scenario.name, scenario.when));
        return ExitCode::SUCCESS;
    }
    if let Some(filter) = filters.iter().find(|filter| !chosen.iter().any(|scenario| scenario.name.contains(*filter))) {
        eprintln!("service-linux: no scenario matches {filter:?}");
        return ExitCode::from(2);
    }
    if !cfg!(target_os = "linux") {
        eprintln!("service-linux: needs Linux with systemd and a container engine");
        return ExitCode::from(2);
    }
    chosen.retain(|scenario| filters.is_empty() || filters.iter().any(|filter| scenario.name.contains(filter)));
    let lab = Lab::prepare();
    let is_disposable = env::var("HAMN_LX_DISPOSABLE").is_ok_and(|value| value == "1");
    let (mut failed, mut left_out) = (Vec::new(), Vec::new());
    for when in [When::Shared, When::Alone, When::Disposable] {
        let group: Vec<&Scenario> = chosen.iter().filter(|scenario| scenario.when == when).collect();
        if when == When::Disposable && !is_disposable {
            left_out = group;
            continue;
        }
        failed.extend(run(&lab, &group, if when == When::Shared { workers() } else { 1 }));
    }
    drop(lab);
    for scenario in &left_out {
        eprintln!("NOT RUN {}: needs HAMN_LX_DISPOSABLE=1", scenario.name);
    }
    let count = chosen.len() - left_out.len();
    if failed.is_empty() && count > 0 {
        println!("PASS: {count} scenarios of services on Linux, {} not run", left_out.len());
        return ExitCode::SUCCESS;
    }
    eprintln!("service-linux: {} of {count} failed: {}", failed.len(), failed.join(", "));
    ExitCode::FAILURE
}
fn workers() -> usize {
    env::var("HAMN_LX_WORKERS").ok().and_then(|count| count.parse().ok()).filter(|count| *count > 0).unwrap_or(8)
}

/// Gives the names of those that failed.
fn run<'a>(lab: &Lab, group: &[&'a Scenario], workers: usize) -> Vec<&'a str> {
    let next = AtomicUsize::new(0);
    let work = || {
        let mut failed = Vec::new();
        while let Some(scenario) = group.get(next.fetch_add(1, Ordering::Relaxed)) {
            let began = Instant::now();
            // A thread with its name, which the message of a panic tells.
            let ended = std::thread::scope(|scope| {
                let body = || panic::catch_unwind(AssertUnwindSafe(|| (scenario.run)(lab))).is_ok();
                let thread = std::thread::Builder::new().name(scenario.name.clone()).spawn_scoped(scope, body);
                thread.expect("a thread for a scenario").join().unwrap_or(false)
            });
            eprintln!(
                "{} {} ({:.1}s)",
                if ended { "ok" } else { "FAILED" },
                scenario.name,
                began.elapsed().as_secs_f64()
            );
            failed.extend((!ended).then_some(scenario.name.as_str()));
        }
        failed
    };
    std::thread::scope(|scope| {
        let threads: Vec<_> = (0..workers.min(group.len())).map(|_| scope.spawn(work)).collect();
        threads.into_iter().flat_map(|thread| thread.join().expect("a worker")).collect()
    })
}

/// The name of an image is `REPOSITORY:PID` of the suite that loaded it, or
/// `REPOSITORY-LABEL:PID` for that of one scenario.
const REPOSITORY: &str = "hamn-lx";

impl Lab {
    fn prepare() -> Self {
        let engine = Engine::new(Path::new("/var/run/docker.sock"));
        assert!(engine.answers(), "no engine answers on {}", engine.socket.display());
        let home = env::var_os("HOME").map(PathBuf::from).expect("HOME");
        let root = home.canonicalize().expect("the home folder").join(".hamn-lx");
        fs::create_dir_all(&root).expect("make the folder of the HOMEs");
        let image = format!("{REPOSITORY}:{}", std::process::id());
        let lab = Self { hamn: crate::support::hamn(), engine, image, root };
        lab.sweep();
        app::load(&lab.engine, &lab.image);
        lab.be_a_home();
        lab
    }
    /// A container of another home than those of the scenarios: with it none of
    /// their `vm delete` takes the image of the connection helper, which other
    /// suites and scenarios in this engine start helpers from.
    fn be_a_home(&self) {
        let name = format!("{REPOSITORY}.{}", std::process::id());
        let body = json!({"Image": self.image, "Cmd": ["/app"], "Labels": {"dev.hamn.home": name}}).to_string();
        let path = format!("/containers/create?name={name}");
        let (status, answer) = self.engine.send("POST", &path, "application/json", body.as_bytes());
        assert_eq!(status, 201, "{}", String::from_utf8_lossy(&answer));
    }
    /// Removes what suites left that were killed. One that still runs has a
    /// process with the number that is in the names.
    fn sweep(&self) {
        let is_gone = |pid: &str| pid.parse::<u32>().is_ok() && !Path::new("/proc").join(pid).exists();
        for entry in fs::read_dir(&self.root).expect("the folder of the HOMEs").flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let mut parts = name.split('-');
            if !parts.next().is_some_and(is_gone) {
                continue;
            }
            eprintln!("removing {name} of a suite that was killed");
            match parts.next_back().unwrap_or_default() {
                "engine" => home::clean_up(|| disposable::remove_engine(&entry.path())),
                port => drop(Home::at(self, entry.path(), port.parse().expect("the folder of a scenario"))),
            }
        }
        let containers = self.engine.get("/containers/json?all=true").expect("a list");
        for container in containers.as_array().into_iter().flatten() {
            let name = container["Names"][0].as_str().unwrap_or_default();
            if name.strip_prefix(&format!("/{REPOSITORY}.")).is_some_and(is_gone) {
                self.engine.change("DELETE", &format!("/containers{name}"));
            }
        }
        let images = self.engine.get("/images/json").expect("a list");
        let tags = images.as_array().into_iter().flatten().filter_map(|image| image["RepoTags"].as_array()).flatten();
        for tag in tags.filter_map(|tag| tag.as_str()) {
            let ours = tag.strip_prefix(REPOSITORY).filter(|rest| rest.starts_with([':', '-']));
            if ours.and_then(|rest| rest.split_once(':')).is_some_and(|(_, pid)| is_gone(pid)) {
                self.engine.change("DELETE", &format!("/images/{tag}"));
            }
        }
    }
}
impl Drop for Lab {
    fn drop(&mut self) {
        self.engine.change("DELETE", &format!("/containers/{REPOSITORY}.{}", std::process::id()));
        self.engine.change("DELETE", &format!("/images/{}", self.image));
        // Fails while another suite has a HOME in it.
        let _ = fs::remove_dir(&self.root);
    }
}
