//! One service in a HOME of its own: the commands of Hamn for it, clients of its
//! address, and what of it is in the engine, in systemd and among the processes.
//! When it is dropped, everything of this HOME is removed, and after a failure
//! it is told first.
use super::app;
use super::engine::{Container, Engine};
use super::proxy::Proxy;
use crate::support::api_fixtures;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// What all scenarios share.
pub struct Lab {
    /// The program under test.
    pub hamn: PathBuf,
    pub engine: Engine,
    /// Tag of the image of `app`.
    pub image: String,
    /// The folder of all HOMEs. It is short: the path of a socket has 107 bytes.
    pub root: PathBuf,
    /// The scenarios that ended before they had looked at what they are for.
    pub not_run: Mutex<Vec<String>>,
}
impl Lab {
    /// For the scenario that this thread runs: it has seen nothing, and why.
    pub fn is_not_run(&self, why: &str) {
        let name = std::thread::current().name().expect("the thread of a scenario").to_owned();
        eprintln!("NOT RUN {name}: {why}");
        self.not_run.lock().unwrap().push(name);
    }
}

/// What a client got.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Got {
    Answer(u16, String),
    /// Nobody listens.
    Refused,
    /// The connection ended before the answer did: what had come, or why.
    Cut(String),
    /// Nothing in the time that it waits.
    Silence,
}
impl Got {
    /// Of an answer of `/`: at which start of the container.
    pub fn start(&self) -> usize {
        match self {
            Self::Answer(200, body) => body.strip_prefix("start ").and_then(|start| start.parse().ok()),
            _ => None,
        }
        .unwrap_or_else(|| panic!("no answer of the service: {self:?}"))
    }
}

/// The longest wake: `readyTimeout`, the clean-up before it and its brake.
const CLIENT: Duration = Duration::from_secs(120);
const COMMAND: Duration = Duration::from_secs(240);
pub const IDLE: u64 = 10;
/// For `define`.
pub const DATA: &str = "  data: {mountPoint: /data, sizeGiB: 1}\n";

pub struct Home<'a> {
    pub lab: &'a Lab,
    pub path: PathBuf,
    /// `lab.hamn`, or a name of it in this HOME that a scenario can take away.
    pub hamn: PathBuf,
    pub engine: Engine,
    pub port: u16,
    proxy: Option<Proxy>,
    began: Instant,
}

impl<'a> Home<'a> {
    /// `mode`: words for `app::command`. `idle`: whether it ever sleeps, after `IDLE`
    /// seconds.
    pub fn new(lab: &'a Lab, label: &str, mode: &str, idle: bool) -> Self {
        let port = free_port();
        let home = Self::at(lab, lab.root.join(format!("{}-{label}-{port}", std::process::id())), port);
        fs::DirBuilder::new().mode(0o700).create(&home.path).expect("make a HOME");
        home.define("web", mode, idle, "");
        home
    }
    /// One that is there already.
    pub fn at(lab: &'a Lab, path: PathBuf, port: u16) -> Self {
        let (hamn, engine) = (lab.hamn.clone(), lab.engine.clone());
        Self { lab, path, hamn, engine, port, proxy: None, began: Instant::now() }
    }
    /// With a proxy before the engine, on which the service is registered.
    pub fn behind_proxy(lab: &'a Lab, label: &str, mode: &str, idle: bool) -> Self {
        let mut home = Self::new(lab, label, mode, idle);
        home.proxy = Some(Proxy::new(&home.path.join("engine.sock"), &lab.engine.socket));
        home
    }
    pub fn proxy(&self) -> &Proxy {
        self.proxy.as_ref().expect("made with a proxy")
    }
    /// Writes the definition of a service; `web` has the address of this home.
    pub fn define(&self, name: &str, mode: &str, idle: bool, more: &str) {
        let words: Vec<&str> = mode.split(' ').collect();
        let mut text = format!(
            "apiVersion: hamn/v1\nkind: Service\nmetadata: {{name: {name}}}\nspec:\n  image: {{profile: default, reference: \"{}\"}}\n  \
             command: {:?}\n  protocol: http\n  port: 80\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n{more}",
            self.lab.image,
            app::command(&words),
        );
        if name == "web" {
            let _ = writeln!(text, "  listen: \"127.0.0.1:{}\"", self.port);
        }
        if idle {
            let _ = writeln!(text, "  idleSeconds: {IDLE}");
        }
        fs::write(self.path.join(format!("{name}.yaml")), text).expect("write a definition");
    }
    /// A name of the program that a scenario can take away.
    pub fn own_program(&mut self) {
        self.hamn = self.path.join("hamn");
        fs::hard_link(&self.lab.hamn, &self.hamn)
            .or_else(|_| fs::copy(&self.lab.hamn, &self.hamn).map(drop))
            .expect("a program");
    }

    // The commands of Hamn.

    pub fn begin(&self, words: &[&str]) -> Begun {
        self.begin_with(words, &[])
    }
    fn begin_with(&self, words: &[&str], more: &[(&str, &str)]) -> Begun {
        let mut command = self.command(words);
        command.envs(more.iter().copied());
        let child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn();
        Begun { child: child.expect("start hamn"), what: words.join(" ") }
    }
    pub fn command(&self, words: &[&str]) -> Command {
        let mut command = Command::new(&self.hamn);
        command.arg("--headless").args(words).current_dir(&self.path);
        for (name, value) in self.environment() {
            command.env(name, value);
        }
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("HAMN_") {
                command.env_remove(name);
            }
        }
        command
    }
    /// What the service is registered with.
    pub fn environment(&self) -> [(&'static str, String); 2] {
        let socket = if self.proxy.is_some() { self.path.join("engine.sock") } else { self.engine.socket.clone() };
        [("HOME", self.path.display().to_string()), ("DOCKER_HOST", format!("unix://{}", socket.display()))]
    }
    /// `vm apply` of `web.yaml` with these options.
    pub fn begin_apply(&self, options: &[&str]) -> Begun {
        self.begin_apply_with(options, &[])
    }
    /// With these variables as well.
    pub fn begin_apply_with(&self, options: &[&str], more: &[(&str, &str)]) -> Begun {
        let words = ["vm", "apply", "--profile", "web", "--file", "web.yaml", "--yes"];
        self.begin_with(&[&words, options].concat(), more)
    }
    /// Changes the definition of `web`.
    pub fn edit(&self, from: &str, to: &str) {
        let path = self.path.join("web.yaml");
        let text = fs::read_to_string(&path).expect("a definition");
        assert!(text.contains(from), "no {from:?} in {text}");
        fs::write(path, text.replace(from, to)).expect("write a definition");
    }
    /// `vm OPERATION` of `web`; its options can follow the operation.
    pub fn begin_vm(&self, operation: &str) -> Begun {
        self.begin_vm_of("web", operation)
    }
    pub fn begin_vm_of(&self, name: &str, operation: &str) -> Begun {
        let file = self.path.join(format!("{name}.yaml"));
        let mut words = vec!["vm"];
        words.extend(operation.split(' '));
        words.extend(["--profile", name]);
        if words[1] == "apply" {
            words.extend(["--file", file.to_str().expect("a path of this suite")]);
        }
        if !matches!(operation, "status" | "logs") {
            words.push("--yes");
        }
        self.begin(&words)
    }
    /// The whole answer.
    pub fn vm(&self, operation: &str) -> Value {
        self.begin_vm(operation).end()
    }
    /// The data of a success.
    pub fn done(&self, operation: &str) -> Value {
        data(self.vm(operation))
    }
    pub fn done_of(&self, name: &str, operation: &str) -> Value {
        data(self.begin_vm_of(name, operation).end())
    }
    pub fn state(&self) -> String {
        self.done("status")["state"].as_str().expect("a state").to_owned()
    }
    /// Registered and started; the first start of its container has answered.
    pub fn started(self) -> Self {
        self.done("apply");
        self.done("start");
        assert_eq!(self.get("/").start(), 1);
        self
    }
    /// Asleep without the wait: a run that is told to end ends as an unused one,
    /// and the address stays open.
    pub fn sleep_now(&self) {
        self.signal("service-run", libc::SIGTERM);
        self.until("asleep", 40, || self.is_asleep());
    }
    /// No process of Hamn and no container runs, the address is open, and systemd
    /// has ended the run: after a kill it waits for some seconds first.
    pub fn is_asleep(&self) -> bool {
        self.processes().is_empty() && self.left_on().is_empty() && self.listens() && {
            let shown = systemctl(&["show", "--property=ActiveState", "--value", &self.unit("service")]);
            matches!(String::from_utf8_lossy(&shown.stdout).trim(), "inactive" | "failed")
        }
    }
    /// Names of its data volumes.
    pub fn volumes(&self) -> Vec<String> {
        let volumes = self.engine.labelled("/volumes?", &self.hash().expect("a registered service"));
        volumes.iter().filter_map(|volume| volume["Name"].as_str()).map(str::to_owned).collect()
    }
    /// Names of its networks, by the label or by the name, whatever they are for.
    pub fn networks(&self) -> Vec<String> {
        let hash = self.own_hash();
        let all = self.engine.get("/networks").expect("a list");
        let ours = all.as_array().into_iter().flatten().filter(|network| {
            network["Labels"]["dev.hamn.home"] == hash.as_str() || network["Name"].as_str().is_some_and(|name| name.contains(&hash))
        });
        let mut names: Vec<String> = ours.filter_map(|network| Some(network["Name"].as_str()?.to_owned())).collect();
        names.sort();
        names
    }
    /// The containers that look something up, of any state.
    pub fn probes(&self) -> Vec<Container> {
        self.containers().into_iter().filter(|container| container.name.contains(".probe-")).collect()
    }
    /// As after a restart of the computer: the next start or wake tries again
    /// whether other containers are kept out of the network. While it is asleep.
    pub fn isolation_is_old(&self) {
        let path = self.folder().join("service-engine.json");
        let mut record: Value = serde_json::from_slice(&fs::read(&path).expect("a record")).expect("JSON");
        if !record["isolation"].is_null() {
            record["isolation"]["bootId"] = "00000000-0000-0000-0000-000000000000".into();
        }
        // In place, so that it stays the private file that it is.
        fs::write(path, record.to_string()).expect("write a record");
    }
    pub fn folder(&self) -> PathBuf {
        self.path.join(".hamn/web")
    }

    // Clients of its address.

    pub fn get(&self, path: &str) -> Got {
        get(self.port, path)
    }
    pub fn client(&self, path: &str) -> JoinHandle<Got> {
        let (port, path) = (self.port, path.to_owned());
        client(move || get(port, &path))
    }
    /// As the service `caller`, which has to be registered with `connects: [web]`.
    pub fn client_of_the_mesh(&self) -> JoinHandle<Got> {
        let socket = self.folder().join("mesh.sock");
        client(move || {
            let opened = UnixStream::connect(socket).and_then(|mut stream| {
                stream.set_read_timeout(Some(CLIENT))?;
                stream.write_all(b"{\"from\":\"caller\"}\n")?;
                let mut line = Vec::new();
                while line.last() != Some(&b'\n') {
                    let mut byte = [0];
                    stream.read_exact(&mut byte)?;
                    line.push(byte[0]);
                }
                Ok((stream, line))
            });
            match opened {
                Ok((stream, line)) if line == b"{\"ok\":true}\n" => ask(Framed { stream, left: 0 }, "/"),
                Ok((_, line)) => Got::Answer(0, String::from_utf8_lossy(&line).trim().to_owned()),
                Err(error) => failed(&error),
            }
        })
    }
    pub fn refused(&self, when: &str) {
        assert_eq!(self.get("/"), Got::Refused, "{when}");
    }

    // What there is of it.

    /// The hash of this HOME, once Hamn has written it down.
    pub fn hash(&self) -> Option<String> {
        let services = fs::read_dir(self.path.join(".hamn")).ok()?;
        let records = services.filter_map(|entry| fs::read(entry.ok()?.path().join("service-engine.json")).ok());
        let mut hashes =
            records.filter_map(|text| Some(serde_json::from_slice::<Value>(&text).ok()?["home"].as_str()?.to_owned()));
        hashes.next()
    }
    /// The same without what Hamn has written, which a scenario moves away and
    /// which could be a copy from another home: what is removed goes by this.
    pub fn own_hash(&self) -> String {
        let machine = fs::read_to_string("/etc/machine-id").unwrap_or_default();
        hash_of(user(), &self.path.join(".hamn"), machine.trim_end())
    }
    pub fn containers(&self) -> Vec<Container> {
        self.engine.containers(&self.own_hash())
    }
    /// The container of `web`.
    pub fn container(&self) -> Container {
        let mut services = self.containers().into_iter().filter(|container| container.name.contains(".web.service."));
        let container = services.next().expect("the container of the service");
        assert_eq!(services.next(), None, "a second container of the service");
        container
    }
    /// Containers that must not be there while nothing is on: what runs, and
    /// each helper, also one that never ran.
    pub fn left_on(&self) -> Vec<Container> {
        let is_off =
            |container: &Container| container.is_service() && matches!(container.state.as_str(), "exited" | "created");
        self.containers().into_iter().filter(|container| !is_off(container)).collect()
    }
    /// Those of this HOME: PID and first argument.
    pub fn processes(&self) -> Vec<(i32, String)> {
        let home = format!("HOME={}", self.path.display()).into_bytes();
        let numbers =
            fs::read_dir("/proc").expect("/proc").filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok());
        let of_hamn = |pid: i32| {
            let read = |file: &str| fs::read(format!("/proc/{pid}/{file}")).ok();
            let environment = read("environ")?;
            let words = read("cmdline")?;
            let mut words = words.split(|byte| *byte == 0);
            let is_hamn = words.next()? == self.hamn.as_os_str().as_encoded_bytes();
            let mode = String::from_utf8_lossy(words.next()?).into_owned();
            (is_hamn && environment.split(|byte| *byte == 0).any(|entry| entry == home)).then_some((pid, mode))
        };
        numbers.filter_map(of_hamn).collect()
    }
    pub fn signal(&self, mode: &str, signal: i32) -> usize {
        self.signal_each(&[mode], signal)
    }
    /// From one look at the processes: the end of a run starts a clean-up, which
    /// is not there yet for this.
    pub fn signal_each(&self, modes: &[&str], signal: i32) -> usize {
        let of_mode = |process: &&(i32, String)| modes.contains(&process.1.as_str());
        let processes = self.processes();
        processes
            .iter()
            .filter(of_mode)
            .filter(|(pid, _)| {
                // SAFETY: a plain system call.
                unsafe { libc::kill(*pid, signal) == 0 }
            })
            .count()
    }
    /// SIGKILL to the one run that there is.
    pub fn kill_the_run(&self) {
        assert_eq!(self.signal("service-run", libc::SIGKILL), 1, "{:?}", self.processes());
    }
    pub fn is_cleaning(&self) -> bool {
        self.processes().iter().any(|(_, mode)| mode == "service-clean")
    }
    /// Now and a second later: what an engine still does for a client that has
    /// gone comes late.
    pub fn nothing_is_on(&self, when: &str) {
        for look in 0..2 {
            std::thread::sleep(Duration::from_secs(look));
            let (processes, containers) = (self.processes(), self.left_on());
            assert!(processes.is_empty() && containers.is_empty(), "{when}: {processes:?} {containers:?}");
        }
    }
    /// `vm stop`, and that it is one.
    pub fn stopped(&self, when: &str) {
        self.done("stop");
        self.refused(when);
        self.nothing_is_on(when);
    }
    /// The same for `web` and another service.
    pub fn stopped_with(&self, other: &str, when: &str) {
        self.done("stop");
        self.done_of(other, "stop");
        self.refused(when);
        self.nothing_is_on(when);
    }
    /// Number of the socket that listens on the address, as the kernel has it.
    pub fn socket(&self) -> Option<u64> {
        let port = format!("0100007F:{:04X}", self.port);
        let table = fs::read_to_string("/proc/net/tcp").expect("/proc/net/tcp");
        table.lines().find_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            (fields.get(1) == Some(&port.as_str()) && fields.get(3) == Some(&"0A")).then(|| fields[9].parse().ok())?
        })
    }
    pub fn listens(&self) -> bool {
        self.socket().is_some()
    }
    /// Files and folders of its units.
    pub fn units(&self) -> Vec<PathBuf> {
        let hash = self.own_hash();
        let wants = ["sockets.target.wants", "default.target.wants"].map(|folder| user_units().join(folder));
        let folders = [runtime_units(), user_units()].into_iter().chain(wants);
        let entries = folders.filter_map(|folder| fs::read_dir(folder).ok()).flatten().filter_map(io::Result::ok);
        let ours = entries.filter(|entry| entry.file_name().to_string_lossy().contains(&format!("hamn-{hash}-")));
        let mut paths: Vec<PathBuf> = ours.map(|entry| entry.path()).collect();
        paths.sort();
        paths
    }
    /// `socket`, `service` or `reopen.timer` of `web`.
    pub fn unit(&self, kind: &str) -> String {
        let between = if kind == "reopen.timer" { '-' } else { '.' };
        format!("hamn-{}-web{between}{kind}", self.hash().expect("a registered service"))
    }
    pub fn journal(&self) -> String {
        let hash = self.own_hash();
        let since = format!("--since=-{}s", self.began.elapsed().as_secs() + 1);
        let units = format!("--unit=hamn-{hash}-*");
        let output = run("journalctl", &["--user", "--no-pager", "--quiet", "--output=short-precise", &units, &since]);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }
    /// Asks again every 50 ms.
    pub fn until(&self, what: &str, seconds: u64, mut is_so: impl FnMut() -> bool) {
        let began = Instant::now();
        while !is_so() {
            assert!(began.elapsed().as_secs() < seconds, "not {what} after {seconds} s");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn describe(&self) -> String {
        let mut text = format!("--- {}\n", self.path.display());
        let _ = writeln!(text, "containers: {:?}", self.containers());
        let _ = writeln!(text, "processes: {:?}; units: {:?}", self.processes(), self.units());
        for file in ["service-result.json", "operation.json", "service-start.json"] {
            let _ =
                writeln!(text, "{file}: {}", fs::read_to_string(self.folder().join(file)).unwrap_or_default().trim());
        }
        if let Some(proxy) = &self.proxy {
            let _ = writeln!(text, "last requests:\n  {}", proxy.last(12).join("\n  "));
        }
        let journal = self.journal();
        let lines: Vec<&str> = journal.lines().collect();
        let _ = writeln!(text, "journal:\n  {}", lines[lines.len().saturating_sub(25)..].join("\n  "));
        text
    }
    /// Removes everything, by the hash and not by what the commands say; gives
    /// what is left. The folder stays with it: the next suite finds it by that.
    fn remove(&self) -> Vec<String> {
        let units: BTreeSet<String> =
            self.units().iter().filter_map(|path| Some(path.file_name()?.to_str()?.to_owned())).collect();
        if !units.is_empty() {
            let of_systemd: Vec<&str> = units.iter().map(String::as_str).filter(|name| !name.ends_with(".d")).collect();
            systemctl(&[&["stop"], &of_systemd[..]].concat());
            for path in self.units() {
                let _ = if path.is_dir() { fs::remove_dir_all(&path) } else { fs::remove_file(&path) };
            }
            systemctl(&["daemon-reload"]);
            systemctl(&[&["reset-failed"], &of_systemd[..]].concat());
        }
        for (pid, _) in self.processes() {
            // SAFETY: a plain system call.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let mut left = if self.engine.answers() {
            self.engine.remove_all_of(&self.own_hash())
        } else {
            self.hash().map(|hash| format!("what the engine has of {hash}: it does not answer")).into_iter().collect()
        };
        let mounts = fs::read_to_string("/proc/self/mounts").unwrap_or_default();
        let below = format!("{}/", self.path.display());
        for folder in
            mounts.lines().filter_map(|line| line.split(' ').nth(1)).filter(|folder| folder.starts_with(&below))
        {
            sudo(&["umount", "-l", folder]);
        }
        left.extend(self.units().iter().map(|path| path.display().to_string()));
        left.extend(self.socket().map(|_| format!("a socket on port {}", self.port)));
        if left.is_empty() {
            left.extend(fs::remove_dir_all(&self.path).err().map(|error| format!("{}: {error}", self.path.display())));
        }
        left
    }
}
impl Drop for Home<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Also in a thread of its own: it fails with an engine that is off, and
            // everything is still to be removed.
            let _ = std::thread::scope(|scope| scope.spawn(|| eprintln!("{}", self.describe())).join());
        }
        clean_up(|| self.remove());
    }
}
/// As Hamn makes it, of the number of the user, the folder `.hamn` without links
/// and the machine-id, which can be empty.
fn hash_of(user: u32, folder: &Path, machine: &str) -> String {
    let mut hash = Sha256::new().chain_update(user.to_string()).chain_update([0]);
    hash.update(folder.as_os_str().as_encoded_bytes());
    if !machine.is_empty() {
        hash = hash.chain_update([0]).chain_update(machine);
    }
    hash.finalize()[..8].iter().map(|byte| format!("{byte:02x}")).collect()
}
/// `remove` gives what it left, which is a failure. It has a thread of its own: a
/// second panic while the first one unwinds would end this process, and what the
/// other scenarios have would stay.
pub fn clean_up(remove: impl FnOnce() -> Vec<String> + Send) {
    let left = std::thread::scope(|scope| scope.spawn(remove).join());
    let left = left.unwrap_or_else(|_| vec!["all that comes after a clean-up that failed".to_owned()]);
    if std::thread::panicking() && !left.is_empty() {
        eprintln!("left behind: {left:?}");
    }
    assert!(std::thread::panicking() || left.is_empty(), "left behind: {left:?}");
}

/// Every client has an answer of the service; gives at which starts.
pub fn served(clients: impl IntoIterator<Item = JoinHandle<Got>>, when: &str) -> Vec<usize> {
    let got: Vec<Got> = clients.into_iter().map(|client| client.join().expect("a client")).collect();
    assert!(got.iter().all(|got| matches!(got, Got::Answer(200, _))), "{when}: {got:?}");
    got.iter().map(Got::start).collect()
}

/// A command of Hamn that runs. One that nobody has ended is killed with it.
pub struct Begun {
    child: Child,
    what: String,
}
impl Begun {
    /// Its answer, which has to come.
    pub fn end(mut self) -> Value {
        let Some(captured) = api_fixtures::communicate(&mut self.child, COMMAND) else {
            panic!("hamn {} did not end in {COMMAND:?}", self.what);
        };
        let text = String::from_utf8_lossy(&captured.stdout);
        // All of it: whoever reads the output of a headless command parses one document.
        let answer: Option<Value> = serde_json::from_str(&text).ok();
        let answer = answer.unwrap_or_else(|| {
            panic!("hamn {} gave no answer: {text:?} {}", self.what, String::from_utf8_lossy(&captured.stderr))
        });
        assert_eq!(captured.status.code(), Some(i32::from(answer["ok"] != true)), "hamn {}: {answer}", self.what);
        answer
    }
    /// As Ctrl-C does.
    pub fn interrupt(&self) {
        // SAFETY: a plain system call; the child is not reaped yet.
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, libc::SIGINT) }, 0);
    }
    pub fn kill(mut self) {
        self.child.kill().expect("kill a command");
        self.child.wait().expect("reap a command");
    }
    pub fn is_over(&mut self) -> bool {
        self.child.try_wait().expect("wait for a command").is_some()
    }
}
impl Drop for Begun {
    fn drop(&mut self) {
        // Neither does anything to a command that was waited for.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
pub fn data(mut answer: Value) -> Value {
    assert_eq!(answer["ok"], true, "{answer}");
    answer["data"].take()
}
/// The error of a command that has to fail.
pub fn error(mut answer: Value) -> Value {
    assert_eq!(answer["ok"], false, "{answer}");
    answer["error"].take()
}

pub fn get(port: u16, path: &str) -> Got {
    match TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(10)) {
        Ok(stream) => stream.set_read_timeout(Some(CLIENT)).map_or_else(|error| failed(&error), |()| ask(stream, path)),
        Err(error) => failed(&error),
    }
}
fn ask(mut stream: impl Read + Write, path: &str) -> Got {
    let mut answer = Vec::new();
    let asked =
        write!(stream, "GET {path} HTTP/1.1\r\nHost: web\r\n\r\n").and_then(|()| stream.read_to_end(&mut answer));
    let answer = String::from_utf8_lossy(&answer);
    let whole = answer.split_once("\r\n\r\n").and_then(|(head, body)| {
        let length: usize = head.lines().find_map(|line| line.strip_prefix("Content-Length: ")?.parse().ok())?;
        let status = head.split(' ').nth(1)?.parse().ok()?;
        (body.len() == length).then(|| Got::Answer(status, body.trim_end().to_owned()))
    });
    match (whole, asked) {
        (Some(whole), _) => whole,
        (None, Err(error)) => failed(&error),
        (None, Ok(_)) => Got::Cut(answer.into_owned()),
    }
}
/// A connection between services after its first lines: DATA (1) and END (3) of
/// guest/helper/PROTOCOL.md, each with its length and the number 1.
struct Framed {
    stream: UnixStream,
    /// Of the DATA that is being read.
    left: usize,
}
impl Write for Framed {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = bytes.len().min(1024);
        self.stream.write_all(&[1, 0, (count >> 8) as u8, count as u8, 0, 0, 0, 1])?;
        self.stream.write_all(&bytes[..count])?;
        Ok(count)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Read for Framed {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.left == 0 {
            let mut header = [0; 8];
            self.stream.read_exact(&mut header)?;
            if header[0] == 3 {
                return Ok(0);
            }
            self.left = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
        }
        let most = buffer.len().min(self.left);
        let count = self.stream.read(&mut buffer[..most])?;
        self.left -= count;
        Ok(count)
    }
}
fn failed(error: &io::Error) -> Got {
    match error.kind() {
        io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound => Got::Refused,
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => Got::Silence,
        _ => Got::Cut(error.to_string()),
    }
}
fn client(body: impl FnOnce() -> Got + Send + 'static) -> JoinHandle<Got> {
    // Hundreds of them wait at the same time.
    std::thread::Builder::new().stack_size(128 << 10).spawn(body).expect("a thread for a client")
}

/// Below the ports that the kernel gives to clients, so that nobody has one by
/// chance.
pub fn free_port() -> u16 {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let first = std::process::id() as usize;
    loop {
        let port = 24000 + ((first * 37 + NEXT.fetch_add(1, Ordering::Relaxed)) % 8000) as u16;
        if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
}

pub fn run(program: &str, arguments: &[&str]) -> Output {
    Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .unwrap_or_else(|error| panic!("{program}: {error}"))
}
pub fn systemctl(arguments: &[&str]) -> Output {
    run("systemctl", &[&["--user"], arguments].concat())
}
/// Must succeed.
pub fn sudo(arguments: &[&str]) -> String {
    let output = run("sudo", &[&["-n"], arguments].concat());
    assert!(output.status.success(), "sudo {arguments:?}: {}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}
pub fn user() -> u32 {
    // SAFETY: a plain system call that cannot fail.
    unsafe { libc::geteuid() }
}
/// Where the user manager reads units until the last logout.
pub fn runtime_units() -> PathBuf {
    PathBuf::from(format!("/run/user/{}/systemd/user", user()))
}
/// Where it reads those that stay. A HOME of a scenario has a link to it for
/// `atLogin`.
pub fn user_units() -> PathBuf {
    let home = std::env::var_os("HOME").expect("HOME");
    Path::new(&home).join(".config/systemd/user")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// The same names as in `control/service/policy/identity.rs`.
    #[test]
    fn a_home_has_the_hash_that_hamn_gives_it() {
        let id = "8c1f0f4a1b2c3d4e5f60718293a4b5c6";
        assert_eq!(hash_of(1000, Path::new("/home/me/.hamn"), id), "62644d58b7b14677");
        assert_eq!(hash_of(1000, Path::new("/home/me/.hamn"), ""), "70511332319cd4ca");
    }

    #[test]
    fn a_client_tells_an_answer_from_one_that_was_cut() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        for (sent, got) in [
            ("HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nstart 2", Got::Answer(200, "start 2".into())),
            ("HTTP/1.1 503 No\r\nContent-Length: 5\r\n\r\nbusy\n", Got::Answer(503, "busy".into())),
            ("HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nstart", Got::Cut(String::new())),
            ("", Got::Cut(String::new())),
        ] {
            let client = client(move || get(port, "/"));
            let mut stream = listener.accept().unwrap().0;
            // Closing with unread input would reset the connection.
            let mut request = [0; 4096];
            while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                let end = request.iter().position(|byte| *byte == 0).unwrap();
                assert!(stream.read(&mut request[end..]).unwrap() > 0);
            }
            stream.write_all(sent.as_bytes()).unwrap();
            drop(stream);
            match (client.join().unwrap(), got) {
                (Got::Cut(_), Got::Cut(_)) => {}
                (is, wanted) => assert_eq!(is, wanted),
            }
        }
        // The port of a client never listens. That of the listener could for a
        // moment more, in a process that another test starts.
        let client = TcpStream::connect(("127.0.0.1", port)).unwrap();
        assert_eq!(get(client.local_addr().unwrap().port(), "/"), Got::Refused);
    }

    fn begun(script: &str) -> Begun {
        let mut command = Command::new("sh");
        command.args(["-c", script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        Begun { child: command.spawn().unwrap(), what: script.to_owned() }
    }
    #[test]
    fn a_command_ends_with_the_code_of_its_answer() {
        assert_eq!(begun("echo '{\"ok\":true}'").end()["ok"], true);
        assert_eq!(begun("echo '{\"ok\":false}'; exit 1").end()["ok"], false);
        for script in ["echo '{\"ok\":true}'; exit 1", "echo '{\"ok\":false}'", "echo '{\"ok\":true}'; kill -9 $$"] {
            assert!(std::panic::catch_unwind(|| begun(script).end()).is_err(), "{script}");
        }
    }
    #[test]
    fn a_command_that_nobody_ended_is_gone_with_its_scenario() {
        let begun = begun("exec sleep 600");
        let pid = begun.child.id() as i32;
        drop(begun);
        // SAFETY: a plain system call; signal 0 only asks. A zombie would still be there.
        assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    }
}
