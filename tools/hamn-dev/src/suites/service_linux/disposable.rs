//! What needs a computer that nobody uses: engines that stop, users that log
//! out, no process left, a reboot. Beside it what uses the second engine, and
//! disturbs nobody but itself.
use super::app;
use super::engine::Engine;
use super::home::{Got, Home, Lab, clean_up, error, sudo, user, user_units};
use super::together::takes;
use super::{Scenario, When, scenario};
use serde_json::{Value, json};
use std::net::TcpStream;
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

pub fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("second_engine", When::Shared, second_engine),
        scenario("second_engine_off", When::Alone, second_engine_off),
        scenario("prunes", When::Alone, prunes),
        scenario("engine_off", When::Alone, engine_off),
        scenario("never_sleeps/engine_restarts", When::Disposable, |lab| engine_restarts(lab, false)),
        scenario("never_sleeps/engine_restarts_with_live_restore", When::Disposable, |lab| engine_restarts(lab, true)),
        scenario("never_sleeps/engine_off_for_long", When::Disposable, engine_off_for_long),
        scenario("engine_restart", When::Disposable, engine_restart),
        scenario("reopen/no_process_left", When::Disposable, no_process_left),
        scenario("e8_logout", When::Disposable, logout),
        scenario("reboot", When::Disposable, reboot),
    ]
}

/// A dockerd with its own data, socket, networks and rules. The namespaces are
/// those of a holder, so that they outlive a restart of the engine.
struct SecondEngine {
    folder: PathBuf,
    engine: Engine,
}
/// Units of root, by the number in the name of the folder.
fn engine_units(folder: &Path) -> [String; 2] {
    let name = folder.file_name().unwrap_or_default().to_string_lossy();
    [format!("hamn-lx-{name}.service"), format!("hamn-lx-{name}-holder.service")]
}
pub fn remove_engine(folder: &Path) -> Vec<String> {
    // A container would outlive its engine.
    let own = Engine::new(&folder.join("docker.sock"));
    if own.answers() {
        for container in own.get("/containers/json?all=true").expect("a list").as_array().into_iter().flatten() {
            own.change("DELETE", &format!("/containers/{}?force=true", container["Id"].as_str().unwrap_or_default()));
        }
    }
    let [engine, holder] = engine_units(folder);
    // The unit of the engine has all that dockerd started for itself.
    let kill = "systemctl kill --kill-whom=all --signal=KILL \"$1\" \"$2\"; systemctl stop \"$1\" \"$2\"; \
                systemctl reset-failed \"$1\" \"$2\"; rm -rf -- \"$3\"";
    let folder = folder.display().to_string();
    sudo(&["sh", "-c", &format!("({kill}) 2>/dev/null; true"), "sh", &engine, &holder, &folder]);
    Path::new(&folder).exists().then_some(folder).into_iter().collect()
}
impl SecondEngine {
    fn new(lab: &Lab, live_restore: bool) -> Self {
        let folder = lab.root.join(format!("{}-engine", std::process::id()));
        fs::DirBuilder::new().mode(0o755).create(&folder).expect("make a folder for an engine");
        let settings = json!({"live-restore": live_restore, "features": {"containerd-snapshotter": false}});
        fs::write(folder.join("daemon.json"), settings.to_string()).unwrap();
        let this = Self { engine: Engine::new(&folder.join("docker.sock")), folder };
        let [_, holder] = engine_units(&this.folder);
        let unit = format!("--unit={holder}");
        // Without a containerd there, dockerd starts one of its own.
        sudo(&[
            "systemd-run",
            "--quiet",
            "--collect",
            &unit,
            "--property=PrivateNetwork=yes",
            "--property=TemporaryFileSystem=/run/containerd",
            "sleep",
            "infinity",
        ]);
        this.start();
        app::load(&this.engine, &lab.image);
        this
    }
    fn start(&self) {
        let [engine, holder] = engine_units(&self.folder);
        let pid = sudo(&["systemctl", "show", "--property=MainPID", "--value", &holder]);
        // Shims and containers outlive it, as with the docker.service of Docker.
        // Where they do, the unit is still loaded and cannot be made again.
        let script = "systemctl start \"$1\" 2>/dev/null || exec systemd-run --quiet --collect --unit=\"$1\" \
                      --property=KillMode=process --property=Delegate=yes nsenter --target \"$2\" --mount --net \
                      dockerd --config-file \"$3/daemon.json\" --data-root \"$3/data\" --exec-root \"$3/exec\" \
                      --pidfile \"$3/pid\" --host \"unix://$3/docker.sock\"";
        sudo(&["sh", "-c", script, "sh", &engine, &pid, &self.folder.display().to_string()]);
        let began = Instant::now();
        while !self.engine.answers() {
            assert!(began.elapsed().as_secs() < 60, "the second engine does not answer; see journalctl -u {engine}");
            thread::sleep(Duration::from_millis(100));
        }
    }
    fn stop(&self) {
        sudo(&["systemctl", "stop", &engine_units(&self.folder)[0]]);
        assert!(!self.engine.answers());
    }
    /// A HOME whose service is on this engine.
    fn home<'a>(&self, lab: &'a Lab, idle: bool) -> Home<'a> {
        let mut home = Home::new(lab, "second", "serve 80", idle);
        home.engine = self.engine.clone();
        home
    }
}
impl Drop for SecondEngine {
    fn drop(&mut self) {
        clean_up(|| remove_engine(&self.folder));
    }
}

fn second_engine(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let home = second.home(lab, true).started();
    home.sleep_now();
    assert_eq!(home.get("/").start(), 2);
    let of_first = lab.engine.containers(&home.hash().expect("a registered service"));
    assert!(of_first.is_empty(), "{of_first:?}");
    home.stopped("after vm stop");
}

/// What was started in another engine on this kernel counts while that engine is
/// off. An engine where nothing is on refuses nobody.
fn second_engine_off(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let mut home = Home::new(lab, "far", "serve 80", true);
    takes(&home, "web", 0.58);
    home.define("far", "serve 80", false, "");
    takes(&home, "far", 0.58);
    let home_engine = std::mem::replace(&mut home.engine, second.engine.clone());
    home.done_of("far", "apply");
    home.done_of("far", "start");
    home.engine = home_engine;
    home.done("apply");
    let refused = |when: &str| {
        let error = error(home.vm("start"));
        assert_eq!(error["code"], "admissionRefused", "{when}: {error}");
        assert_eq!(error["details"]["runningProfiles"][0]["name"], "far", "{when}: {error}");
    };
    refused("while far runs");
    second.stop();
    refused("while its engine is off");
    second.start();
    home.done_of("far", "stop");
    home.done("start");
    home.get("/").start();
    home.sleep_now();
    second.stop();
    assert_eq!(home.get("/").start(), 2);
    home.stopped("after vm stop");
}

/// The prune commands of Docker while the service sleeps, on an engine where
/// nobody else has anything.
fn prunes(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let home = second.home(lab, true).started();
    home.get("/keep/a").start();
    let prune = |what: &str, filters: &str| {
        home.sleep_now();
        let (status, said) = second.engine.send("POST", &format!("/{what}/prune{filters}"), "application/json", b"");
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&said));
        serde_json::from_slice::<Value>(&said).unwrap()
    };
    let gone = prune("networks", "");
    assert_eq!(gone["NetworksDeleted"].as_array().map(Vec::len), Some(1), "{gone}");
    assert_eq!(home.get("/").start(), 2);
    let gone = prune("images", "?filters=%7B%22dangling%22%3A%5B%22false%22%5D%7D");
    assert!(gone.to_string().contains("hamn/helper:"), "{gone}");
    assert_eq!(home.get("/").start(), 3);
    assert_eq!(home.get("/kept"), Got::Answer(200, "a".into()));
    assert_eq!(home.done("status")["rootDiskLostMs"], Value::Null);

    let gone = prune("containers", "");
    assert_eq!(gone["ContainersDeleted"].as_array().map(Vec::len), Some(1), "{gone}");
    assert_eq!(home.get("/").start(), 1);
    assert!(home.done("status")["rootDiskLostMs"].is_u64());
    home.stopped("after vm stop");
}

/// A stop that the engine cannot confirm closes the address, ends all of Hamn
/// in time, and says that it failed.
fn engine_off(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let home = second.home(lab, true).started();
    second.stop();
    let began = Instant::now();
    let error = error(home.vm("stop"));
    assert!(began.elapsed().as_secs() < 60, "vm stop took {:?}", began.elapsed());
    assert!(error["message"].as_str().unwrap().contains("its address is closed"), "{error}");
    home.refused("after vm stop");
    home.until("without a process of Hamn", 5, || home.processes().is_empty());
    second.start();
    home.stopped("with the engine");
}

/// The state is asked of files and of the run, so this wakes nobody.
fn runs_again(home: &Home, seconds: u64) {
    home.until("running without a connection", seconds, || home.state() == "running");
    home.get("/").start();
    assert_eq!(home.get("/kept"), Got::Answer(200, "a".into()));
}
fn engine_restarts(lab: &Lab, live_restore: bool) {
    let second = SecondEngine::new(lab, live_restore);
    let home = second.home(lab, false).started();
    home.get("/keep/a").start();
    for _ in 0..2 {
        second.stop();
        second.start();
        runs_again(&home, 90);
    }
    home.stopped("after vm stop");
}
fn engine_off_for_long(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let home = second.home(lab, false).started();
    home.get("/keep/a").start();
    second.stop();
    let began = Instant::now();
    while began.elapsed().as_secs() < 75 {
        assert!(home.listens(), "closed after {:?}", began.elapsed());
        thread::sleep(Duration::from_millis(200));
    }
    second.start();
    runs_again(&home, 90);
    home.stopped("after vm stop");
}

/// The engine of this computer.
fn engine_restart(lab: &Lab) {
    let asleep = Home::new(lab, "asleep", "serve 80", true).started();
    asleep.get("/keep/a").start();
    asleep.sleep_now();
    let awake = Home::new(lab, "awake", "serve 80", true).started();
    awake.get("/keep/a").start();
    sudo(&["systemctl", "restart", "docker.service"]);
    awake.until("an engine that answers", 60, || lab.engine.answers());
    for home in [&asleep, &awake] {
        // A run that lost its engine answers with an error, and the next one serves.
        home.until("served", 90, || matches!(home.get("/kept"), Got::Answer(200, text) if text == "a"));
        home.stopped("after vm stop");
    }
}

/// The user manager has no process left for the run: systemd closes the address,
/// and the timer opens it.
fn no_process_left(lab: &Lab) {
    let home = Home::new(lab, "pids", "serve 80", true).started();
    home.sleep_now();
    let id = user();
    let limit = format!("/sys/fs/cgroup/user.slice/user-{id}.slice/user@{id}.service/pids.max");
    // It takes the limit back itself, whatever becomes of this process.
    let script = "old=$(cat \"$1\"); echo 1 > \"$1\"; sleep 6; echo \"$old\" > \"$1\"";
    let mut limited = Command::new("sudo").args(["-n", "sh", "-c", script, "sh", &limit]).spawn().expect("sudo");
    home.until("limited", 5, || fs::read_to_string(&limit).is_ok_and(|text| text.trim() == "1"));
    let client = TcpStream::connect(("127.0.0.1", home.port));
    home.until("closed", 5, || !home.listens());
    drop(client);
    assert!(limited.wait().unwrap().success());
    home.until("open again", 20, || home.listens());
    assert_eq!(home.get("/").start(), 2);
}

/// Another user of this computer, who can log in and out.
struct Account<'a> {
    lab: &'a Lab,
    name: String,
    folder: PathBuf,
}
const SERVICE_PORT: u16 = 23999;
impl<'a> Account<'a> {
    fn new(lab: &'a Lab) -> Self {
        let name = format!("hamnlx{}", std::process::id());
        sudo(&["useradd", "--create-home", "--shell", "/bin/sh", "--groups", "docker", &name]);
        let folder = PathBuf::from("/home").join(&name);
        let this = Self { lab, name, folder };
        let hamn = this.folder.join("hamn").display().to_string();
        sudo(&["install", "--mode=755", lab.hamn.to_str().unwrap(), &hamn]);
        this
    }
    /// A login of its own, which lasts as long as the script.
    fn login(&self, script: &str) -> Child {
        let user = format!("--property=User={}", self.name);
        let script = format!("cd; h() {{ ./hamn --headless vm \"$@\" --profile web; }}; {script}");
        let arguments = [
            "-n",
            "systemd-run",
            "--quiet",
            "--pipe",
            "--wait",
            "--collect",
            "--property=PAMName=login",
            &user,
            "sh",
            "-c",
            &script,
        ];
        Command::new("sudo").args(arguments).stdin(Stdio::null()).stdout(Stdio::piped()).spawn().expect("sudo")
    }
    /// The data of the command of Hamn that `script` ends with.
    fn does(&self, script: &str) -> Value {
        let output = self.login(script).wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let answer = text.lines().last().and_then(|line| serde_json::from_str::<Value>(line).ok());
        let mut answer = answer.unwrap_or_else(|| panic!("no answer: {text:?}"));
        assert_eq!(answer["ok"], true, "{answer}");
        answer["data"].take()
    }
    fn hash(&self) -> Option<String> {
        let path = self.folder.join(".hamn/web/service-engine.json").display().to_string();
        let text = sudo(&["sh", "-c", "cat \"$1\" 2>/dev/null; true", "sh", &path]);
        Some(serde_json::from_str::<Value>(&text).ok()?["home"].as_str()?.to_owned())
    }
    fn is_open(&self) -> bool {
        TcpStream::connect(("127.0.0.1", SERVICE_PORT)).is_ok()
    }
    /// The last session has ended: some seconds later all of it is off.
    fn is_off(&self, home: &Home) {
        home.until("closed after the logout", 60, || !self.is_open());
        let running = || {
            let containers = self.lab.engine.containers(&self.hash().expect("a registered service"));
            containers.into_iter().filter(|container| !container.is_service() || container.state == "running").count()
        };
        home.until("off after the logout", 60, || running() == 0);
    }
}
impl Drop for Account<'_> {
    fn drop(&mut self) {
        clean_up(|| {
            let hash = self.hash();
            let script =
                "loginctl disable-linger \"$1\"; loginctl terminate-user \"$1\"; sleep 3; userdel --remove \"$1\"";
            sudo(&["sh", "-c", &format!("({script}) >/dev/null 2>&1; true"), "sh", &self.name]);
            let mut left = hash.map_or_else(Vec::new, |hash| self.lab.engine.remove_all_of(&hash));
            left.extend(self.folder.exists().then(|| self.folder.display().to_string()));
            left
        });
    }
}
/// Without linger, the service ends with the last session and not before; with
/// it, it stays; with `atLogin` the next login opens it.
fn logout(lab: &Lab) {
    // Only for its waits and its definition.
    let mut home = Home::new(lab, "logout", "serve 80", true);
    home.port = SERVICE_PORT;
    home.define("web", "serve 80", true, "");
    let account = Account::new(lab);
    let file = account.folder.join("web.yaml").display().to_string();
    sudo(&["install", "--mode=644", home.path.join("web.yaml").to_str().unwrap(), &file]);

    let started = account.does("h apply --file web.yaml --yes >/dev/null; h start --yes");
    let warnings = started["warnings"].to_string();
    assert!(warnings.contains("enable-linger"), "{started}");
    account.is_off(&home);

    let mut other = account.login("sleep 40");
    thread::sleep(Duration::from_secs(1));
    account.does("h start --yes");
    let began = Instant::now();
    while began.elapsed().as_secs() < 25 {
        assert!(account.is_open(), "closed while another session is open");
        thread::sleep(Duration::from_millis(500));
    }
    other.wait().unwrap();
    account.is_off(&home);

    account.does("sed -i 's/^atLogin: false/atLogin: true/' .hamn/web/config.yaml; h start --yes");
    account.is_off(&home);
    let state = account.does("sleep 2; h status")["state"].clone();
    assert_eq!(state, "asleep", "not opened by the login");
    account.is_off(&home);

    sudo(&["loginctl", "enable-linger", &account.name]);
    account.does("h start --yes");
    thread::sleep(Duration::from_secs(25));
    home.get("/").start();
    account.does("h stop --yes");
    assert!(!account.is_open());
}

/// In two halves: the first one registers and says that the computer has to be
/// restarted, the second one looks. It does not restart it.
fn reboot(lab: &Lab) {
    let path = lab.root.with_file_name(".hamn-lx-reboot");
    let (marker, id) = (path.join("before.json"), user().to_string());
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    let Ok(before) = fs::read(&marker) else {
        let port = 23998;
        fs::DirBuilder::new().mode(0o700).create(&path).expect("make a HOME");
        let home = Home::at(lab, path, port);
        fs::create_dir_all(user_units()).unwrap();
        fs::create_dir_all(home.path.join(".config/systemd")).unwrap();
        symlink(user_units(), home.path.join(".config/systemd/user")).unwrap();
        home.define("web", "serve 80", true, "  atLogin: true\n");
        home.define("caller", "serve 80", true, "");
        let home = home.started();
        home.get("/keep/a").start();
        home.done_of("caller", "apply");
        home.done_of("caller", "start");
        let lingers = sudo(&["loginctl", "show-user", "--property=Linger", "--value", &id]);
        sudo(&["loginctl", "enable-linger", &id]);
        fs::write(&marker, json!({"boot": boot, "port": port, "lingers": lingers}).to_string()).unwrap();
        std::mem::forget(home);
        eprintln!("   restart this computer, and then run this scenario again");
        return;
    };
    let before: Value = serde_json::from_slice(&before).unwrap();
    assert_ne!(before["boot"], boot, "this computer has not been restarted yet");
    let home = Home::at(lab, path, before["port"].as_u64().unwrap() as u16);
    if before["lingers"] == "no" {
        sudo(&["loginctl", "disable-linger", &id]);
    }
    assert!(home.listens());
    let units = home.units();
    assert!(!units.iter().any(|unit| unit.to_string_lossy().contains("caller")), "{units:?}");
    assert_eq!(home.get("/kept"), Got::Answer(200, "a".into()));
    assert_eq!(home.get("/").start(), 2);
    home.stopped("after vm stop");
}
