//! What needs a computer that nobody uses: engines that stop, users that log
//! out, no process left, a reboot. Beside it what uses the second engine, and
//! disturbs nobody but itself.
use super::app;
use super::engine::Engine;
use super::home::{DATA, Got, Home, Lab, clean_up, error, sudo, user, user_units};
use super::together::takes;
use super::{Scenario, When, scenario};
use serde_json::{Value, json};
use std::net::{Ipv4Addr, TcpStream};
use std::os::unix::fs::{DirBuilderExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use std::{fs, thread};

pub fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("second_engine", When::Shared, second_engine),
        scenario("second_engine_off", When::Alone, second_engine_off),
        scenario("another_engine_answers", When::Alone, another_engine_answers),
        scenario("engine_without_memory_limits", When::Alone, engine_without_memory_limits),
        scenario("routes", When::Alone, routes),
        scenario("prunes", When::Alone, prunes),
        scenario("engine_off", When::Alone, engine_off),
        scenario("a_look_starts_no_engine", When::Alone, a_look_starts_no_engine),
        scenario("never_sleeps/engine_restarts", When::Disposable, |lab| engine_restarts(lab, false)),
        scenario("never_sleeps/engine_restarts_with_live_restore", When::Disposable, |lab| engine_restarts(lab, true)),
        scenario("never_sleeps/engine_off_for_long", When::Disposable, engine_off_for_long),
        scenario("engine_restart", When::Disposable, engine_restart),
        scenario("reopen/no_process_left", When::Disposable, no_process_left),
        scenario("e8_logout", When::Disposable, logout),
        scenario("e8_ssh_sessions", When::Disposable, ssh_sessions),
        scenario("e8_login/never_sleeps", When::Disposable, a_login_starts_what_never_sleeps),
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
        // Everything of an engine goes, so it has to be the one of this folder.
        let data = own.get("/info").expect("an answer")["DockerRootDir"].take();
        if data != folder.join("data").display().to_string() {
            return vec![format!("{}: its socket is of the engine with the data in {data}", folder.display())];
        }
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
    /// PID of the process that keeps its namespaces.
    fn holder(&self) -> String {
        sudo(&["systemctl", "show", "--property=MainPID", "--value", &engine_units(&self.folder)[1]])
    }
    fn start(&self) {
        let engine = &engine_units(&self.folder)[0];
        let pid = self.holder();
        // Shims and containers outlive it, as with the docker.service of Docker.
        // Where they do, the unit is still loaded and cannot be made again.
        let script = "systemctl start \"$1\" 2>/dev/null || exec systemd-run --quiet --collect --unit=\"$1\" \
                      --property=KillMode=process --property=Delegate=yes nsenter --target \"$2\" --mount --net \
                      dockerd --config-file \"$3/daemon.json\" --data-root \"$3/data\" --exec-root \"$3/exec\" \
                      --pidfile \"$3/pid\" --host \"unix://$3/docker.sock\"";
        sudo(&["sh", "-c", script, "sh", engine, &pid, &self.folder.display().to_string()]);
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
    let home = second.home(lab, true);
    home.define("web", "serve 80", true, DATA);
    let mut home = home.started();
    home.get("/store/a").start();
    home.sleep_now();
    assert_eq!(home.get("/").start(), 2);
    let of_first = |home: &Home| lab.engine.containers(&home.hash().expect("a registered service"));
    assert!(of_first(&home).is_empty(), "{:?}", of_first(&home));
    home.stopped("after vm stop");

    // `DOCKER_HOST` names another one now: no second service beside the first.
    home.engine = lab.engine.clone();
    let refused = error(home.vm("apply"));
    assert_eq!(refused["code"], "conflict", "{refused}");
    assert!(of_first(&home).is_empty());
    // The commands of the service go to its own engine.
    home.done("start");
    assert_eq!(home.get("/stored"), Got::Answer(200, "a".into()));

    home.done("delete");
    let images = second.engine.get("/images/json").expect("a list").to_string();
    assert!(!images.contains("hamn-helper/"), "no other home is in that engine: {images}");
    let moved = home.done("apply");
    let data = second.engine.labelled("/volumes?", &home.hash().unwrap());
    let name = data[0]["Name"].as_str().unwrap();
    assert!(data.len() == 1 && moved["warnings"].to_string().contains(name), "{moved}");
    home.done("start");
    assert!(!matches!(home.get("/stored"), Got::Answer(200, _)));
    home.done("delete --purge");
    assert_eq!(second.engine.labelled("/volumes?", name.split('.').nth(1).unwrap()).len(), 1);
}

/// Another engine answers where the service was registered: it would call
/// everything stopped that still runs in the first one (requirement 13.23).
fn another_engine_answers(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let home = Home::behind_proxy(lab, "turned", "serve 80", true);
    home.define("web", "serve 80", true, DATA);
    let home = home.started();
    home.get("/store/a").start();
    let records = || ["config.yaml", "service-engine.json"].map(|name| fs::read_to_string(home.folder().join(name)).unwrap());
    let lists = ["/containers/json?all=true", "/networks", "/volumes", "/images/json?all=true"];
    let of_second = || lists.map(|list| second.engine.get(list).expect("a list")).map(|mut list| {
        // The layers of images are counted while somebody asks.
        list.as_array_mut().into_iter().flatten().for_each(|row| drop(row.as_object_mut().map(|row| row.remove("SharedSize"))));
        list
    });
    let before = (records(), home.container().id, home.volumes(), home.networks(), of_second());
    home.proxy().turn_to(&second.engine.socket);
    let failure = error(home.vm("stop"));
    let message = failure["message"].as_str().expect("a message");
    assert!(failure["code"] == "conflict" && message.contains("is another one than service web was registered on"), "{failure}");
    assert!(message.contains("address is closed") && message.contains("may still run"), "{failure}");
    home.refused("after a vm stop that failed");
    home.until("without a process of Hamn", 30, || home.processes().is_empty());
    assert_eq!((records(), home.container().id, home.volumes(), home.networks(), of_second()), before);
    home.proxy().turn_to(&lab.engine.socket);
    home.stopped("with the first engine");
    home.done("start");
    assert_eq!(home.get("/stored"), Got::Answer(200, "a".into()));
}

/// An engine that sees no memory controller, whose limits would mean nothing: no
/// registration, no start and no wake (requirement 13.25). The kernel still has
/// one, and only this engine is told that there is none.
fn engine_without_memory_limits(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let home = second.home(lab, true).started();
    home.sleep_now();
    let last = || second.engine.get(&format!("/containers/{}/json", home.container().id)).expect("a container")["State"].take();
    let (before, networks) = (last(), home.networks());
    let has_limits = || second.engine.get("/info").expect("an answer")["MemoryLimit"] == true;
    assert!(has_limits());
    let within = |script: &str| {
        let pid = second.holder();
        let folder = second.folder.display().to_string();
        sudo(&["nsenter", "--target", &pid, "--mount", "sh", "-c", script, "sh", &folder]);
    };
    second.stop();
    within("sed 's/ *memory//' /sys/fs/cgroup/cgroup.controllers > \"$1/controllers\" && \
            mount --bind \"$1/controllers\" /sys/fs/cgroup/cgroup.controllers");
    second.start();
    assert!(!has_limits(), "the engine still sees the controller");
    let says_so = |answer: Value, what: &str| {
        let failure = error(answer);
        eprintln!("   {what}: {failure}");
        assert!(failure["message"].as_str().is_some_and(|text| text.contains("memory")), "{what}: {failure}");
    };
    says_so(home.vm("start"), "start");
    let got = home.get("/");
    assert!(matches!(got, Got::Answer(503, _) | Got::Refused), "{got:?}");
    home.until("without a process of Hamn", 40, || home.processes().is_empty());
    home.nothing_is_on("after a start that was refused");
    home.define("new", "serve 80", true, "");
    says_so(home.begin_vm_of("new", "apply").end(), "apply");
    assert!(!home.path.join(".hamn/new").exists());
    assert!(!home.containers().iter().any(|container| container.name.contains(".new.")), "{:?}", home.containers());
    assert_eq!((last(), home.networks()), (before, networks));

    second.stop();
    within("umount /sys/fs/cgroup/cgroup.controllers");
    second.start();
    home.done("start");
    home.get("/").start();
    home.stopped("after vm stop");
}

/// The computer of the engine has a route to every private address but the 16
/// from 192.168.7.16 on: its LAN and a VPN, which the engine would take.
fn routes(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let mut ranges = vec!["10.0.0.0/8".to_owned(), "172.16.0.0/12".to_owned()];
    for prefix in 17..=28 {
        let free = u32::from(Ipv4Addr::new(192, 168, 7, 16));
        let beside = Ipv4Addr::from((free >> (32 - prefix) ^ 1) << (32 - prefix));
        ranges.push(format!("{beside}/{prefix}"));
    }
    let script = "ip link add lan type dummy && ip link set lan up && for range; do ip route add \"$range\" dev lan || exit 1; done";
    let pid = second.holder();
    let mut command = vec!["nsenter", "--target", &pid, "--net", "sh", "-c", script, "sh"];
    command.extend(ranges.iter().map(String::as_str));
    sudo(&command);
    let home = second.home(lab, true).started();
    let networks = || home.engine.labelled("/networks?", &home.hash().expect("a registered service"));
    assert_eq!(networks()[0]["IPAM"]["Config"][0]["Subnet"], "192.168.7.16/28");
    home.define("other", "serve 80", true, "");
    let refused = error(home.begin_vm_of("other", "apply").end());
    assert!(refused["message"].as_str().unwrap().contains("in use"), "{refused}");
    assert_eq!(networks().len(), 1);
    assert!(!home.containers().iter().any(|container| container.name.contains(".other.")), "{:?}", home.containers());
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
    assert!(gone.to_string().contains("hamn-helper/"), "{gone}");
    assert_eq!(home.get("/").start(), 3);
    assert_eq!(home.get("/kept"), Got::Answer(200, "a".into()));
    assert_eq!(home.done("status")["rootDiskLostMs"], Value::Null);

    let gone = prune("containers", "");
    assert_eq!(gone["ContainersDeleted"].as_array().map(Vec::len), Some(1), "{gone}");
    assert_eq!(home.get("/").start(), 1);
    assert!(home.done("status")["rootDiskLostMs"].is_u64());
    home.stopped("after vm stop");
}

/// What the engine cannot confirm closes the address, ends all of Hamn in time,
/// says that it failed and removes nothing. `vm delete --forget` needs no engine,
/// and the data is there for the next registration.
fn engine_off(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let home = second.home(lab, true);
    home.define("web", "serve 80", true, DATA);
    let home = home.started();
    home.get("/store/a").start();
    home.get("/keep/b").start();
    for operation in ["stop", "reset", "delete", "delete --purge"] {
        second.stop();
        let began = Instant::now();
        let error = error(home.vm(operation));
        assert!(began.elapsed().as_secs() < 60, "vm {operation} took {:?}", began.elapsed());
        assert!(error["message"].as_str().unwrap().contains("address is closed"), "{operation}: {error}");
        home.refused(operation);
        home.until("without a process of Hamn", 5, || home.processes().is_empty());
        second.start();
        home.done("start");
        assert_eq!(home.get("/kept"), Got::Answer(200, "b".into()), "{operation}");
        assert_eq!(home.get("/stored"), Got::Answer(200, "a".into()), "{operation}");
    }
    let (hash, data) = (home.hash().unwrap(), home.volumes());
    second.stop();
    let told = home.done("delete --forget");
    assert!(told["warnings"].to_string().contains(&hash), "{told}");
    home.refused("after vm delete --forget");
    assert!(!home.folder().exists() && home.units().is_empty());
    second.start();
    assert!(!second.engine.containers(&hash).is_empty());

    let home = home.started();
    assert_eq!(home.volumes(), data);
    assert_eq!(home.get("/stored"), Got::Answer(200, "a".into()));
    home.done("delete --purge");
    assert_eq!(second.engine.remove_all_of(&hash), Vec::<String>::new());
}

/// systemd holds the socket of an engine that is off, as `docker.socket` does.
fn a_look_starts_no_engine(lab: &Lab) {
    let second = SecondEngine::new(lab, false);
    let mut home = Home::new(lab, "held", "serve 80", true);
    home.define("far", "serve 80", true, "");
    let first = std::mem::replace(&mut home.engine, second.engine.clone());
    home.done_of("far", "apply");
    home.done_of("far", "start");
    home.engine = first;
    let home = home.started();
    home.sleep_now();
    second.stop();

    let unit = format!("hamn-lx-{}-held", std::process::id());
    let (socket, asked) = (second.folder.join("docker.sock"), second.folder.join("asked"));
    let listen = format!("--socket-property=ListenStream={}", socket.display());
    let unit_name = format!("--unit={unit}");
    let marker = asked.display().to_string();
    sudo(&["systemd-run", "--quiet", "--collect", &unit_name, &listen, "--socket-property=SocketMode=0666", "touch", &marker]);
    let was_asked = || asked.exists();
    let listed = home.begin(&["vm", "list"]).end();
    let status = home.done_of("far", "status");
    let got = home.get("/");
    thread::sleep(Duration::from_secs(1));
    let was_left_alone = !was_asked();
    // Anybody who does connect is seen.
    let connected = std::os::unix::net::UnixStream::connect(&socket).is_ok();
    home.until("asked", 5, was_asked);
    sudo(&["sh", "-c", "systemctl stop \"$1.socket\" \"$1.service\" 2>/dev/null; rm -f \"$2\"", "sh", &unit, &socket.display().to_string()]);
    assert!(was_left_alone && connected, "{listed} {status}");
    assert_eq!(listed["ok"], true, "{listed}");
    assert_eq!(got.start(), 2);
    second.start();
    home.stopped_with("far", "after vm stop");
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
    // A unit of the system takes the limit back, whatever becomes of this process
    // and of what it started.
    let script = "old=$(cat \"$1\"); echo 1 > \"$1\"; sleep 6; echo \"$old\" > \"$1\"";
    let mut limited = Command::new("sudo")
        .args(["-n", "systemd-run", "--quiet", "--wait", "--collect", "sh", "-c", script, "sh", &limit])
        .spawn()
        .expect("sudo");
    home.until("limited", 5, || fs::read_to_string(&limit).is_ok_and(|text| text.trim() == "1"));
    let client = TcpStream::connect(("127.0.0.1", home.port));
    home.until("closed", 5, || !home.listens());
    drop(client);
    assert!(limited.wait().unwrap().success());
    home.until("open again", 20, || home.listens());
    assert_eq!(home.get("/").start(), 2);
}

/// Another user of this computer, who can log in and out.
pub struct Account<'a> {
    lab: &'a Lab,
    name: String,
    folder: PathBuf,
}
/// The name of an account is this and the PID of the suite.
pub const ACCOUNT: &str = "hamnlx";
/// And its comment, by which a later suite knows whose it is.
const COMMENT: &str = "made by hamn-dev test service-linux";
/// Names of the accounts of suites, from the text of /etc/passwd.
pub fn accounts(passwd: &str) -> Vec<String> {
    let rows = passwd.lines().map(|line| line.split(':').collect::<Vec<_>>());
    let ours = rows.filter(|row| row[0].starts_with(ACCOUNT) && row.get(4) == Some(&COMMENT));
    ours.map(|row| row[0].to_owned()).collect()
}
const SERVICE_PORT: u16 = 23999;
impl<'a> Account<'a> {
    /// One that is there already.
    pub fn at(lab: &'a Lab, name: String) -> Self {
        let folder = PathBuf::from("/home").join(&name);
        Self { lab, name, folder }
    }
    fn new(lab: &'a Lab) -> Self {
        let name = format!("{ACCOUNT}{}", std::process::id());
        sudo(&["useradd", "--create-home", "--shell", "/bin/sh", "--comment", COMMENT, "--groups", "docker", &name]);
        let this = Self::at(lab, name);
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
    /// A login through the sshd of this computer, with a key that is made in
    /// `folder` for this account alone, and goes with both.
    fn ssh(&self, folder: &Path, script: &str) -> Child {
        let (key, known) = (folder.join("key"), folder.join("known_hosts"));
        if !key.exists() {
            let made = Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&key).status();
            assert!(made.expect("ssh-keygen").success());
            let public = folder.join("key.pub").display().to_string();
            let install = "install -d -o \"$1\" -g \"$1\" -m 700 \"$2/.ssh\" && \
                           install -o \"$1\" -g \"$1\" -m 600 \"$3\" \"$2/.ssh/authorized_keys\"";
            sudo(&["sh", "-c", install, "sh", &self.name, &self.folder.display().to_string(), &public]);
        }
        let script = format!("h() {{ ./hamn --headless vm \"$@\" --profile web; }}; {script}");
        let known = format!("UserKnownHostsFile={}", known.display());
        let options = ["BatchMode=yes", "IdentitiesOnly=yes", "StrictHostKeyChecking=accept-new", "LogLevel=ERROR", &known];
        let mut command = Command::new("ssh");
        command.args(["-F", "none", "-i"]).arg(&key).args(options.iter().flat_map(|option| ["-o", option]));
        command.arg(format!("{}@127.0.0.1", self.name)).arg(script);
        command.stdin(Stdio::null()).stdout(Stdio::piped()).spawn().expect("ssh")
    }
    /// Its sessions that are open, as logind has them: the service that made each.
    fn sessions(&self) -> Vec<String> {
        let script = "for id in $(loginctl list-sessions --no-legend | awk -v user=\"$1\" '$3 == user {print $1}'); do \
                      loginctl show-session -p Service -p Class -p State \"$id\" 2>/dev/null | tr '\\n' ' '; echo; done";
        let text = sudo(&["sh", "-c", script, "sh", &self.name]);
        let is_open = |line: &&str| line.contains("Class=user") && !line.contains("State=closing");
        let service = |line: &str| line.split(' ').find_map(|word| word.strip_prefix("Service=").map(str::to_owned));
        text.lines().filter(is_open).filter_map(service).collect()
    }
    /// The data of the command of Hamn that `script` ends with.
    fn does(&self, script: &str) -> Value {
        Self::data_of(self.login(script))
    }
    fn data_of(login: Child) -> Value {
        let output = login.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        let answer = serde_json::from_str::<Value>(&text).ok();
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

/// Two logins through sshd at the same time: the service that one of them has
/// started outlives it as long as the other one is there, and not longer.
fn ssh_sessions(lab: &Lab) {
    // Only for its waits, its definition and the key.
    let mut home = Home::new(lab, "ssh", "serve 80", true);
    home.port = SERVICE_PORT;
    home.define("web", "serve 80", true, "");
    let account = Account::new(lab);
    let file = account.folder.join("web.yaml").display().to_string();
    sudo(&["install", "--mode=644", home.path.join("web.yaml").to_str().unwrap(), &file]);

    let mut other = account.ssh(&home.path, "echo there; sleep 60");
    home.until("one session", 20, || account.sessions() == ["sshd"]);
    let one = account.ssh(&home.path, "h apply --file web.yaml --yes >/dev/null; h start --yes; sleep 5");
    home.until("two sessions", 20, || account.sessions() == ["sshd", "sshd"]);
    let started = Account::data_of(one);
    assert_eq!(started["state"], "running", "{started}");
    home.until("one session again", 20, || account.sessions() == ["sshd"]);
    let began = Instant::now();
    // Longer than logind and systemd wait after a last session.
    while began.elapsed().as_secs() < 25 {
        assert!(account.is_open(), "closed {:?} after one of two sessions", began.elapsed());
        thread::sleep(Duration::from_millis(500));
    }
    home.get("/").start();
    assert_eq!(account.sessions(), ["sshd"], "the other one ended too early");
    other.kill().unwrap();
    other.wait().unwrap();
    // Its command goes on without the client, and ends with it here.
    sudo(&["pkill", "-u", &account.name, "-x", "sleep"]);
    home.until("no session", 20, || account.sessions().is_empty());
    account.is_off(&home);
}

/// Requirement 13.20, with `atLogin` as `vm apply` stores it.
fn a_login_starts_what_never_sleeps(lab: &Lab) {
    // Only for its waits and its definition.
    let mut home = Home::new(lab, "login", "serve 80", false);
    home.port = SERVICE_PORT;
    home.define("web", "serve 80", false, "  atLogin: true\n");
    let account = Account::new(lab);
    let file = account.folder.join("web.yaml").display().to_string();
    sudo(&["install", "--mode=644", home.path.join("web.yaml").to_str().unwrap(), &file]);
    account.does("h apply --file web.yaml --start --yes");
    account.is_off(&home);
    // Nobody connects.
    let status = account.does("n=0; until h status | grep -q '\"state\":\"running\"' || [ $n = 30 ]; do n=$((n+1)); sleep 1; done; h status");
    assert_eq!(status["state"], "running", "not started by the login: {status}");
    account.is_off(&home);
    // Nor by one after `vm stop`.
    account.does("h stop --yes");
    assert_eq!(account.does("sleep 5; h status")["state"], "stopped");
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_of_the_user_is_none_of_a_suite() {
        let passwd = format!(
            "root:x:0:0:root:/root:/bin/bash\nhamnlx12:x:1001:1001:{COMMENT}:/home/hamnlx12:/bin/sh\n\
             hamnlx13:x:1002:1002::/home/hamnlx13:/bin/sh\nsomebody:x:1003:1003:{COMMENT}:/home/somebody:/bin/sh\nshort\n"
        );
        assert_eq!(accounts(&passwd), ["hamnlx12"]);
    }
}
