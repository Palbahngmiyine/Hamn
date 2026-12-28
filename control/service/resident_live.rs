//! The program itself as `service-host`, with a real Docker Engine and systemd.
//! A run needs
//! - HAMN_SERVICE_TEST_PROGRAM: hamn, built with the connection helper;
//! - HAMN_SERVICE_TEST_IMAGE: an image that answers HTTP on port 80;
//! - HAMN_SERVICE_TEST_HIDDEN: a program that runs its arguments as this user
//!   and with this HOME where /run/systemd is empty.
use serde_json::Value;
use std::{
    fs, io,
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name}"))
}

/// Services with names of their own in a home of their own.
struct Live {
    home: PathBuf,
    names: Vec<String>,
}
#[derive(Clone, Copy, PartialEq)]
enum Where {
    /// Without a systemd user manager.
    Hidden,
    Here,
}
use Where::{Here, Hidden};
impl Live {
    fn new(label: &str) -> Self {
        let home = std::env::temp_dir().join(format!("{label}-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        Self { home: fs::canonicalize(home).unwrap(), names: Vec::new() }
    }
    fn begin(&self, place: Where, verb: &str, name: &str) -> Child {
        let hamn = setting("HAMN_SERVICE_TEST_PROGRAM");
        let mut command = match place {
            // A script can have a file open that its commands inherit.
            Here => {
                let mut command = Command::new("sh");
                command.args(["-c", "exec 7</etc/passwd && exec \"$@\"", "sh"]).arg(hamn);
                command
            }
            Hidden => {
                let mut command = Command::new(setting("HAMN_SERVICE_TEST_HIDDEN"));
                command.arg(hamn);
                command
            }
        };
        command.args(["--headless", "vm", verb, "--profile", name, "--timeout", "150"]).env("HOME", &self.home);
        if verb != "status" {
            command.arg("--yes");
        }
        if verb == "apply" {
            command.arg("--file").arg(self.home.join(format!("{name}.yaml")));
        }
        command.stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap()
    }
    /// Its `data`, or its error as text.
    fn end(child: Child) -> Result<Value, String> {
        let output = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        let told = || format!("{text} {}", String::from_utf8_lossy(&output.stderr));
        let mut answer: Value =
            serde_json::from_str(text.trim().lines().last().unwrap_or_default()).unwrap_or_else(|_| panic!("{}", told()));
        if answer["ok"] == true { Ok(answer["data"].take()) } else { Err(answer["error"].to_string()) }
    }
    fn vm(&self, place: Where, verb: &str, name: &str) -> Value {
        Self::end(self.begin(place, verb, name)).unwrap_or_else(|error| panic!("vm {verb} {name}: {error}"))
    }
    /// Registered. Its port. `lines`: further keys.
    fn add(&mut self, place: Where, name: &str, listens: bool, lines: &str) -> (String, u16) {
        let (name, port) = self.define(name, listens, lines);
        self.vm(place, "apply", &name);
        (name, port)
    }
    fn define(&mut self, name: &str, listens: bool, lines: &str) -> (String, u16) {
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let name = format!("{name}-{}", std::process::id());
        let image = setting("HAMN_SERVICE_TEST_IMAGE");
        let listen = if listens { format!("  listen: \"127.0.0.1:{port}\"\n  protocol: http\n") } else { String::new() };
        let text = format!(
            "apiVersion: hamn/v1\nkind: Service\nmetadata: {{name: {name}}}\nspec:\n  \
             image: {{profile: default, reference: \"{image}\"}}\n{listen}  port: 80\n  cpus: 1\n  \
             memoryMiB: 128\n  rootGiB: 1\n{lines}"
        );
        fs::write(self.home.join(format!("{name}.yaml")), text).unwrap();
        self.names.push(name.clone());
        (name, port)
    }
    /// `service-host` or `service-run` of this home.
    fn processes(&self, mode: &str) -> Vec<i32> {
        let home = format!("HOME={}", self.home.display());
        let is_ours = |pid: &i32| {
            let read = |file: &str| fs::read(format!("/proc/{pid}/{file}")).unwrap_or_default();
            let has = |bytes: Vec<u8>, word: &str| bytes.split(|byte| *byte == 0).any(|one| one == word.as_bytes());
            has(read("cmdline"), mode) && has(read("environ"), &home)
        };
        let all = fs::read_dir("/proc").unwrap().filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok());
        all.filter(is_ours).collect()
    }
    fn kill(&self) {
        let host = self.processes("service-host");
        assert_eq!(host.len(), 1, "{host:?}");
        // SAFETY: a plain system call.
        assert_eq!(unsafe { libc::kill(host[0], libc::SIGKILL) }, 0);
        until("the process has gone", || self.processes("service-host").is_empty());
    }
    fn state(&self, name: &str) -> String {
        self.vm(Hidden, "status", name)["state"].as_str().unwrap().to_owned()
    }
}
/// Containers of this service that run.
fn on(name: &str) -> Vec<String> {
    let filter = format!("name=\\.{name}\\.");
    let output = Command::new("docker").args(["ps", "--format", "{{.Names}}", "--filter", &filter]).output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout).unwrap().lines().map(str::to_owned).collect()
}
impl Drop for Live {
    fn drop(&mut self) {
        for name in &self.names {
            for place in [Hidden, Here] {
                let _ = self.begin(place, "stop", name).wait();
            }
            // Of this home only: another one can have a service of this name.
            // Without a record nothing was made.
            let record = fs::read(self.home.join(".hamn").join(name).join("service-engine.json")).unwrap_or_default();
            let record: Value = serde_json::from_slice(&record).unwrap_or_default();
            let Some(home) = record["home"].as_str().filter(|home| !home.is_empty()) else { continue };
            let script = format!(
                "docker rm -f -v $(docker ps -aq --filter 'name=^/?hamn\\.{home}\\.{name}\\.'); \
                 docker network rm $(docker network ls -q --filter 'name=^hamn\\.{home}\\.{name}\\.'); \
                 docker rmi $(docker images --format '{{{{.Repository}}}}:{{{{.Tag}}}}' 'hamn-service/{home}' | grep -- '-{name}$')"
            );
            let _ = Command::new("sh").args(["-c", &script]).output();
        }
        for pid in self.processes("service-host") {
            // SAFETY: a plain system call.
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let _ = fs::remove_dir_all(&self.home);
    }
}
fn until(what: &str, mut is_so: impl FnMut() -> bool) {
    let begun = Instant::now();
    while !is_so() {
        assert!(begun.elapsed() < Duration::from_secs(40), "not within 40 s: {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}
/// The status line of an answer.
fn get(port: u16) -> io::Result<String> {
    use std::io::{Read, Write};
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(Duration::from_secs(60)))?;
    stream.write_all(b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer.lines().next().unwrap_or_default().to_owned())
}
fn answers(port: u16) {
    assert_eq!(get(port).unwrap(), "HTTP/1.1 200 OK");
}
fn is_refused(port: u16) -> bool {
    get(port).is_err_and(|error| error.kind() == io::ErrorKind::ConnectionRefused)
}

/// Rows 17-11 and 17-29.
#[test]
#[ignore = "needs a Docker Engine and systemd"]
fn resident_flow() {
    let mut live = Live::new("flow");
    let (web, port) = live.add(Hidden, "flow", true, "  idleSeconds: 10\n");
    let (db, _) = live.add(Hidden, "flowdb", false, "  idleSeconds: 10\n");
    let started = live.vm(Hidden, "start", &web);
    assert!(started["warnings"].to_string().contains("service-host"), "{started}");
    answers(port);
    let host = live.processes("service-host");
    assert_eq!(host.len(), 1);
    // Nothing of the command, its folder, its terminal or its descriptors.
    let link = |name: &str| fs::read_link(format!("/proc/{}/{name}", host[0])).unwrap();
    assert_eq!(link("cwd"), live.home.join(".hamn"));
    for descriptor in 0..3 {
        assert_eq!(link(&format!("fd/{descriptor}")).to_str(), Some("/dev/null"));
    }
    // SAFETY: a plain system call.
    assert_eq!(unsafe { libc::getsid(host[0]) }, host[0]);

    until("asleep", || on(&web).is_empty());
    until("asleep", || live.state(&web) == "asleep");
    answers(port);
    assert_eq!(live.state(&web), "running");
    live.vm(Hidden, "stop", &web);
    assert!(is_refused(port) && on(&web).is_empty() && live.state(&web) == "stopped");
    until("the process has ended", || live.processes("service-host").is_empty());

    // By the one, then by the other, with and without an address for clients.
    for name in [&web, &db] {
        live.vm(Hidden, "start", name);
    }
    // One that runs stays where it is, with its connections.
    live.vm(Here, "start", &db);
    assert!(live.processes("service-run").is_empty());
    for (name, left) in [(&web, 1), (&db, 0)] {
        until("asleep", || live.state(name) == "asleep");
        live.vm(Here, "start", name);
        assert_eq!(live.vm(Here, "status", name)["state"], "running");
        // The service and its connection helper.
        assert_eq!((live.processes("service-run").len(), on(name).len()), (1, 2));
        until("a process that has something open", || live.processes("service-host").len() == left);
        until("asleep", || live.processes("service-run").is_empty());
    }
    answers(port);
    for name in [&web, &db] {
        live.vm(Here, "stop", name);
        assert!(on(name).is_empty());
    }
    assert!(is_refused(port) && live.processes("service-run").is_empty());
}

/// systemd is there and loses the sockets of this home.
#[test]
#[ignore = "needs a Docker Engine and systemd"]
fn a_home_that_systemd_cannot_serve_has_the_process() {
    let mut live = Live::new("odd é \"'");
    let (web, port) = live.add(Here, "odd", true, "  idleSeconds: 10\n");
    live.vm(Here, "start", &web);
    answers(port);
    let host = live.processes("service-host");
    assert_eq!((host.len(), live.processes("service-run").len()), (1, 0));
    let descriptors = fs::read_dir(format!("/proc/{}/fd", host[0])).unwrap();
    let open: Vec<_> = descriptors.filter_map(|entry| fs::read_link(entry.unwrap().path()).ok()).collect();
    assert!(!open.contains(&PathBuf::from("/etc/passwd")), "it keeps what the script had open: {open:?}");
    live.vm(Here, "stop", &web);
    assert!(is_refused(port));

    let (login, port) = live.define("oddlogin", true, "  idleSeconds: 10\n  atLogin: true\n");
    let refused = Live::end(live.begin(Here, "apply", &login)).unwrap_err();
    assert!(refused.contains("atLogin") && is_refused(port), "{refused}");
}

/// Rows 17-12, 17-13, 17-14 and 17-26.
#[test]
#[ignore = "needs a Docker Engine and systemd"]
fn resident_killed() {
    let mut live = Live::new("killed");
    let (web, port) = live.add(Hidden, "killed", true, "  idleSeconds: 60\n");
    let (db, db_port) = live.add(Hidden, "killeddb", true, "");
    for child in [&web, &db].map(|name| live.begin(Hidden, "start", name)) {
        Live::end(child).unwrap();
    }
    assert_eq!(live.processes("service-host").len(), 1, "two first starts, one process");
    answers(port);
    // It never sleeps, and was not asked by a client.
    assert!(!on(&db).is_empty());

    live.kill();
    let status = live.vm(Hidden, "status", &web);
    assert!(status["state"] == "closed" && status["reason"].to_string().contains("vm start"), "{status}");
    assert!(is_refused(port) && !on(&web).is_empty(), "nobody has ended it");

    live.vm(Hidden, "start", &db);
    until("off without a connection", || on(&web).is_empty());
    answers(db_port);
    until("asleep", || live.state(&web) == "asleep");
    answers(port);

    live.kill();
    for name in [&web, &db] {
        live.vm(Hidden, "stop", name);
        assert!(on(name).is_empty() && live.state(name) == "stopped");
    }
    assert!(live.processes("service-host").is_empty());
}
