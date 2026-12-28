//! The units of a service and the user manager that runs them (design 17.5).
//! The files are written here and everything else is asked of `systemctl`, whose
//! exit code never counts as the outcome: a start whose service failed can end
//! with 0, and a stop of a unit that is not loaded does not. What holds is what
//! `show` and /proc/net say afterwards.
use super::{
    address::{Run, Seen, status_of},
    driver::End,
    engine::Engines,
    mesh::Mesh,
    modes::finish,
    objects::{GRACE, Probes},
    policy::Listen,
    spec::Spec,
    store::{LockName, Service, Store},
    switch,
    wake::{self, Context},
};
#[cfg(unix)]
use super::{
    address::{self, Door},
    driver::{self, Status},
    listener::Listener,
    modes::told_to_stop,
    resident::Command,
};
use crate::model::{Failure, Result};
#[cfg(unix)]
use serde_json::json;
use std::{
    collections::BTreeSet,
    fs, io,
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    process::Output,
    sync::Arc,
    time::Duration,
};
#[cfg(unix)]
use tokio_util::sync::CancellationToken;

/// `systemctl --user`, `journalctl --user` or `loginctl` with these arguments,
/// ended after 10 s (a stop: 100 s). A test gives the answers, so that a manager
/// can fail between two calls.
pub type Call = Arc<
    dyn Fn(&'static str, Vec<String>) -> Pin<Box<dyn Future<Output = io::Result<Output>> + Send>> + Send + Sync,
>;
#[derive(Clone)]
pub struct Manager {
    pub call: Call,
    /// `$XDG_RUNTIME_DIR/systemd/user`, gone after a reboot.
    pub runtime: PathBuf,
    /// `~/.config/systemd/user`, for `atLogin`.
    pub config: PathBuf,
    /// What the units start, with this HOME.
    pub program: PathBuf,
    pub user_home: PathBuf,
    /// /proc/net.
    pub net: PathBuf,
    /// Whether systemd started this computer. Without it no unit can run, and
    /// what is left of one is files.
    pub booted: bool,
}

pub struct Unit {
    pub name: String,
    pub text: String,
}
/// The names of the units of one service: socket, service, re-open timer.
struct Names {
    socket: String,
    service: String,
    timer: String,
}
impl Names {
    fn new(home: &str, service: &str) -> Self {
        let base = format!("hamn-{home}-{service}");
        Self { socket: format!("{base}.socket"), service: format!("{base}.service"), timer: format!("{base}-reopen.timer") }
    }
    fn all(&self) -> [&str; 3] {
        [&self.socket, &self.service, &self.timer]
    }
    /// The service of a file, when it is of this home.
    fn service_of<'a>(home: &str, file: &'a str) -> Option<&'a str> {
        let name = file.strip_prefix("hamn-")?.strip_prefix(home)?.strip_prefix('-')?;
        [".socket", ".service", "-reopen.timer"].iter().find_map(|end| name.strip_suffix(end))
    }
}

/// Whether it keeps a socket below this folder. At a reload, also one for
/// another service, systemd 255 compares the path with an escaped copy, finds
/// another one and drops the socket, while it still says that it listens.
pub fn keeps(folder: &str) -> bool {
    folder.bytes().all(|byte| matches!(byte, b' '..=b'~') && !b"\"'\\".contains(&byte))
}
/// Socket, service, re-open timer. Pure; the texts follow design 17.5.
/// `Err`: a path that no unit file can hold (a control character), or that
/// systemd does not keep.
pub fn units(
    service: &str,
    home: &str,
    spec: &Spec,
    program: &Path,
    user_home: &Path,
    mesh: &Path,
) -> std::result::Result<[Unit; 3], &'static str> {
    let names = Names::new(home, service);
    // systemd replaces no variable in the name of a program, and so has no `$$`.
    // It refuses a name with a quote or a backslash, also a well escaped one.
    let program = program.to_str().filter(|text| !text.contains(['$', '"', '\'', '\\'])).and_then(|text| word(text, false))
        .ok_or("the path of hamn has a `$`, a quote, a backslash or a control character or is not UTF-8")?;
    const HOME: &str = "the home folder has a control character or is not UTF-8";
    let user_home = user_home.to_str().and_then(|text| word(&format!("HOME={text}"), false)).ok_or(HOME)?;
    let mesh = mesh.to_str().filter(|text| keeps(text)).ok_or(
        "systemd loses a socket below a folder whose name has a quote, a backslash or a letter outside of ASCII",
    )?;
    // Not a quoted word: only `%` means something here.
    let mesh = mesh.replace('%', "%%");

    let listen = spec.listen.map(|listen| format!("ListenStream={}\n", address(listen))).unwrap_or_default();
    let wanted_by = |target| {
        if spec.at_login { format!("\n[Install]\nWantedBy={target}\n") } else { String::new() }
    };
    let socket = format!(
        "[Unit]\n\
         Description=Hamn service {service}, address\n\
         StartLimitIntervalSec=0\n\
         OnFailure={timer}\n\
         \n\
         [Socket]\n\
         {listen}\
         ListenStream={mesh}\n\
         Accept=no\n\
         SocketMode=0600\n\
         DirectoryMode=0700\n\
         RemoveOnStop=yes\n\
         Backlog=4096\n\
         {install}",
        timer = names.timer,
        install = wanted_by("sockets.target"),
    );
    let (restart, install) = match spec.idle_ms {
        0 => ("Restart=always\nRestartSec=3\n", wanted_by("default.target")),
        _ => ("Restart=no\n", String::new()),
    };
    // The brake: after every end but the agreed code 10, the next start waits.
    // Without it systemd closes the address after five quick starts.
    let run = format!(
        "[Unit]\n\
         Description=Hamn service {service}\n\
         Requires={socket}\n\
         After={socket} docker.service\n\
         StartLimitIntervalSec=10\n\
         StartLimitBurst=5\n\
         \n\
         [Service]\n\
         Type=exec\n\
         ExecStart={program} service-run \"{service}\"\n\
         ExecStopPost=-{program} service-clean \"{service}\"\n\
         ExecStopPost=/bin/sh -c '[ \"$$EXIT_CODE/$$EXIT_STATUS\" = exited/10 ] || sleep 3'\n\
         Environment={user_home}\n\
         NonBlocking=yes\n\
         KillMode=mixed\n\
         TimeoutStopSec=30\n\
         SuccessExitStatus=10\n\
         {restart}\
         {install}",
        socket = names.socket,
    );
    // Not OnActiveSec=, which every daemon-reload begins anew: other services
    // could put the opening off for ever, and a stop after them would open the
    // address. This counts from when the socket closed.
    let timer = format!(
        "[Timer]\n\
         OnUnitInactiveSec=10\n\
         AccuracySec=1s\n\
         RemainAfterElapse=no\n\
         Unit={}\n",
        names.socket,
    );
    Ok([
        Unit { name: names.socket, text: socket },
        Unit { name: names.service, text: run },
        Unit { name: names.timer, text: timer },
    ])
}
/// One word of ExecStart= or a value of Environment=: quoted, with `%`, `$`,
/// `"` and `\` escaped; `None` for a control character.
pub fn word(text: &str, command: bool) -> Option<String> {
    let mut word = String::from("\"");
    for letter in text.chars() {
        match letter {
            _ if letter.is_control() => return None,
            '%' => word.push_str("%%"),
            '$' if command => word.push_str("$$"),
            '"' | '\\' => word.extend(['\\', letter]),
            _ => word.push(letter),
        }
    }
    word.push('"');
    Some(word)
}
fn address(listen: Listen) -> SocketAddr {
    if listen.ipv6 {
        (Ipv6Addr::LOCALHOST, listen.port).into()
    } else {
        (Ipv4Addr::LOCALHOST, listen.port).into()
    }
}

/// Whether a connection to this socket would start what is behind it: systemd
/// listens there, and the service has not run since.
pub async fn holds(socket: &Path) -> Result<bool> {
    Manager::here().holds(socket).await
}
/// `shown`: one unit after the other, with an empty line between them.
fn waits_at(shown: &str, socket: &Path) -> bool {
    shown.split("\n\n").any(|unit| {
        let mut listens = unit.lines().filter_map(|line| line.strip_prefix("Listen=")?.strip_suffix(" (Stream)"));
        let is_here = |path: &str| path == socket.as_os_str() || fs::canonicalize(path).is_ok_and(|path| path == socket);
        unit.lines().any(|line| line == "SubState=listening") && listens.any(is_here)
    })
}

/// What `show` says of a unit; one that is not loaded is inactive.
#[derive(Default)]
struct Shown {
    loaded: bool,
    active: String,
    result: String,
    job: bool,
    /// Its file is another one now than the one that was loaded.
    outdated: bool,
    enabled: bool,
}
impl Shown {
    /// `failed` stays after a stop, until `reset-failed`.
    fn is_off(&self) -> bool {
        !self.job && matches!(self.active.as_str(), "inactive" | "failed")
    }
    fn parse(text: &str) -> Option<[Self; 3]> {
        let units: Vec<Self> = text
            .split("\n\n")
            .filter(|unit| !unit.trim().is_empty())
            .map(|unit| {
                let mut shown = Self::default();
                for (name, value) in unit.lines().filter_map(|line| line.split_once('=')) {
                    match name {
                        "LoadState" => shown.loaded = value != "not-found",
                        "ActiveState" => shown.active = value.to_owned(),
                        "Result" => shown.result = value.to_owned(),
                        "Job" => shown.job = !matches!(value, "" | "0"),
                        "NeedDaemonReload" => shown.outdated = value == "yes",
                        "UnitFileState" => shown.enabled = value == "enabled",
                        _ => {}
                    }
                }
                shown
            })
            .collect();
        units.try_into().ok().filter(|units: &[Self; 3]| units.iter().all(|unit| !unit.active.is_empty()))
    }
}

fn failed(doing: &str, why: impl std::fmt::Display) -> Failure {
    Failure::new("operationFailed", format!("cannot {doing}: {why}"))
}
/// Of what a program wrote to standard error, or how it ended.
fn complaint(output: &Output) -> String {
    let text = String::from_utf8_lossy(&output.stderr).trim().replace('\n', "; ");
    if text.is_empty() { output.status.to_string() } else { text }
}

impl Manager {
    /// `None`: this computer was not started with systemd. `Err`: it was, and
    /// the manager of this user does not answer or is stopping.
    pub async fn find() -> Result<Option<Self>> {
        let manager = Self::here();
        if !manager.booted {
            return Ok(None);
        }
        manager.answers().await.map(|()| Some(manager))
    }
    async fn answers(&self) -> Result<()> {
        let state = self.systemctl("reach the systemd user manager", &["show", "--property=SystemState"]).await?;
        match state.trim().strip_prefix("SystemState=") {
            Some("stopping") => Err(failed("open an address", "the systemd user manager is stopping")),
            _ => Ok(()),
        }
    }
    /// Asks nobody. For a process that has a `Store`, so HOME is a folder.
    pub fn here() -> Self {
        // A shell of `su` or cron has no variable, and the folder is there.
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|path| path.is_absolute());
        Self::at(runtime.unwrap_or_else(|| Path::new("/run/user").join(user())))
    }
    fn at(runtime: PathBuf) -> Self {
        let home = crate::platform::config_home(cfg!(windows), |name| std::env::var_os(name)).unwrap_or_default();
        let user_home = fs::canonicalize(&home).unwrap_or_else(|_| home.into());
        let environment = runtime.clone();
        Self {
            call: Arc::new(move |program, arguments| {
                // `kill_on_drop`: the client goes, a job that it asked for stays.
                let limit = Duration::from_secs(if arguments.iter().any(|word| word == "stop") { 100 } else { 10 });
                let mut command = tokio::process::Command::new(program);
                // Also when the session bus is that of another manager: the files
                // are written for this one.
                command.args(arguments).env("XDG_RUNTIME_DIR", &environment).env_remove("DBUS_SESSION_BUS_ADDRESS");
                command.stdin(std::process::Stdio::null()).kill_on_drop(true);
                Box::pin(async move { tokio::time::timeout(limit, command.output()).await? })
            }),
            runtime: runtime.join("systemd/user"),
            config: user_home.join(".config/systemd/user"),
            program: std::env::current_exe().unwrap_or_default(),
            user_home,
            net: "/proc/net".into(),
            booted: Path::new("/run/systemd/system").is_dir(),
        }
    }

    async fn run(&self, arguments: &[&str]) -> io::Result<Output> {
        let arguments = std::iter::once("--user").chain(arguments.iter().copied()).map(str::to_owned).collect();
        (self.call)("systemctl", arguments).await
    }
    /// `holds`.
    async fn holds(&self, socket: &Path) -> Result<bool> {
        // Without the file nothing is reached, and so nothing starts.
        let Some(socket) = fs::canonicalize(socket).ok().filter(|_| self.booted) else { return Ok(false) };
        // The runtime folder of a user is `/run/user/<number>`. Elsewhere the
        // socket of either can lie, and that of the user manager is the user's.
        let scopes: &[_] = if socket.starts_with("/run/user") {
            &["--user"]
        } else if is_of_this_user(&socket) && self.runs() {
            &["--system", "--user"]
        } else {
            &["--system"]
        };
        let doing = "ask systemd for its sockets";
        for scope in scopes {
            let asked = [scope, "show", "--property=Listen,SubState", "*.socket"].map(str::to_owned).to_vec();
            let output = (self.call)("systemctl", asked).await.map_err(|error| failed(doing, error))?;
            if !output.status.success() {
                return Err(failed(doing, complaint(&output)));
            }
            if waits_at(&String::from_utf8_lossy(&output.stdout), &socket) {
                return Ok(true);
            }
        }
        Ok(false)
    }
    /// Its standard output after a success.
    async fn systemctl(&self, doing: &str, arguments: &[&str]) -> Result<String> {
        let output = self.run(arguments).await.map_err(|error| failed(doing, error))?;
        if !output.status.success() {
            return Err(failed(doing, complaint(&output)));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
    async fn show(&self, names: &Names) -> Result<[Shown; 3]> {
        let properties = "--property=LoadState,ActiveState,Result,Job,NeedDaemonReload,UnitFileState";
        let [socket, service, timer] = names.all();
        let doing = "ask the systemd user manager";
        let text = self.systemctl(doing, &["show", properties, socket, service, timer]).await?;
        Shown::parse(&text).ok_or_else(|| failed(doing, "it did not tell the state of three units"))
    }

    /// Whether these addresses are listened on, whatever systemd says. A look
    /// by a connection would wake the service.
    fn listens(&self, listen: Option<Listen>, mesh: &Path) -> bool {
        let read = |file: &str| fs::read(self.net.join(file)).unwrap_or_default();
        let client = listen.is_none_or(|listen| {
            let file = read(if listen.ipv6 { "tcp6" } else { "tcp" });
            tcp_listens(&String::from_utf8_lossy(&file), address(listen))
        });
        client && unix_listens(&read("unix"), mesh)
    }

    /// The address of `spec`, and no other, is open and wakes the service.
    /// Closes first what differs. On failure nothing is left behind. Lifecycle
    /// lock held.
    pub async fn open(&self, service: Service<'_>, spec: &Spec) -> Result<()> {
        let doing = format!("open the address of service {}", service.name);
        let doing = doing.as_str();
        let home = service.store.home.to_string();
        let mesh = service.dir().join("mesh.sock");
        // One byte more, and systemd opens the other address only and says that
        // all is well.
        if mesh.as_os_str().len() > 107 {
            return Err(failed(doing, format!("{} has more than 107 bytes", mesh.display())));
        }
        // Linux tells the path of a program that was replaced since with
        // ` (deleted)` at its end.
        if !self.program.is_file() {
            return Err(failed(doing, "hamn was replaced while it ran; repeat the command"));
        }
        let units = units(service.name, &home, spec, &self.program, &self.user_home, &mesh)
            .map_err(|reason| failed(doing, reason))?;
        let names = Names::new(&home, service.name);
        let (folder, other) =
            if spec.at_login { (&self.config, &self.runtime) } else { (&self.runtime, &self.config) };

        let shown = self.show(&names).await?;
        let is_written = |unit: &Unit| {
            let path = folder.join(&unit.name);
            // A pipe in its place would never end.
            path.metadata().is_ok_and(|found| found.is_file() && found.len() == unit.text.len() as u64)
                && fs::read(path).is_ok_and(|text| text == unit.text.as_bytes())
        };
        let [socket, run, _] = &shown;
        if units.iter().all(is_written)
            && units.iter().all(|unit| other.join(&unit.name).symlink_metadata().is_err())
            && shown.iter().all(|unit| unit.loaded && !unit.outdated)
            && socket.active == "active"
            && !socket.job
            && (!spec.at_login || socket.enabled && (spec.idle_ms > 0 || run.enabled))
            && self.listens(spec.listen, &mesh)
        {
            return Ok(());
        }
        self.close(service).await?;
        // systemd removes whatever is there, also what somebody listens on.
        let foreign = match fs::symlink_metadata(&mesh) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            found => !is_socket(&found.map_err(|error| failed(doing, error))?) || self.listens(None, &mesh),
        };
        if foreign {
            return Err(failed(doing, format!("{} is there already; remove it", mesh.display())));
        }

        let opened = async {
            fs::create_dir_all(folder).map_err(|error| failed(doing, format!("{}: {error}", folder.display())))?;
            for unit in &units {
                let path = folder.join(&unit.name);
                put(&path, &unit.text).map_err(|error| failed(doing, format!("{}: {error}", path.display())))?;
            }
            self.systemctl(doing, &["daemon-reload"]).await?;
            if spec.at_login {
                let mut enabled = vec!["enable", &names.socket];
                enabled.extend((spec.idle_ms == 0).then_some(names.service.as_str()));
                self.systemctl(doing, &enabled).await?;
            }
            // Fails for a unit that never ran. Without it, a `vm start` each
            // second would use up the starts that systemd allows (E2).
            let _ = self.run(&["reset-failed", &names.socket, &names.service]).await;
            let started = self.systemctl(doing, &["start", &names.socket]).await;
            match started {
                Ok(_) if self.listens(spec.listen, &mesh) => Ok(()),
                Ok(_) => Err(failed(doing, "systemd says that it is open, and nobody listens there")),
                Err(failure) => Err(failure),
            }
        };
        let failure = match tokio::time::timeout(Duration::from_secs(15), opened).await {
            Ok(Ok(())) => return Ok(()),
            Ok(Err(failure)) => failure,
            Err(_) => failed(doing, "the systemd user manager took more than 15 s"),
        };
        let journal = self.journal(&names.socket).await;
        self.close(service).await.map_err(|left| {
            Failure::new(&failure.code, format!("{}; what is left could not be removed: {}", failure.message, left.message))
        })?;
        // `systemctl` only points to the journal. Now that the address is free of
        // Hamn, the kernel says best what is in the way.
        let taken = spec.listen.map(address).and_then(|address| Some((address, std::net::TcpListener::bind(address).err()?)));
        Err(match taken {
            Some((address, error)) if error.kind() == io::ErrorKind::AddrInUse => {
                Failure::new(&failure.code, format!("another program uses {address}; stop it, or change spec.listen"))
            }
            Some((address, error)) => failed(doing, format!("{address}: {error}")),
            None if journal.is_empty() => failure,
            None => Failure::new(&failure.code, format!("{} ({journal})", failure.message)),
        })
    }
    /// The last lines about a unit, "" when there are none to read.
    async fn journal(&self, unit: &str) -> String {
        let arguments = ["--user", "--unit", unit, "--since=-1min", "--lines=4", "--output=cat", "--quiet", "--no-pager"];
        match (self.call)("journalctl", arguments.map(str::to_owned).to_vec()).await {
            Ok(output) => String::from_utf8_lossy(&output.stdout).trim().replace('\n', "; "),
            Err(_) => String::new(),
        }
    }

    /// Runs the service now, connection or not: ends a run that is not ready and
    /// begins one that reads service-start.json. Does not wait for it.
    pub async fn wake(&self, service: Service<'_>) -> Result<()> {
        let names = recorded(service);
        let _ = self.run(&["reset-failed", &names.socket, &names.service]).await;
        let doing = format!("start service {}", service.name);
        self.systemctl(&doing, &["restart", "--no-block", &names.service]).await.map(drop)
    }
    fn runs(&self) -> bool {
        // Of the manager itself, and there as long as it runs.
        self.booted && self.runtime.with_file_name("private").exists()
    }
    /// No manager of this user runs, and no file of the service is there for the
    /// next one. Asks nobody.
    pub fn has_nothing(&self, service: Service<'_>) -> bool {
        !self.runs() && !self.has_files(service)
    }
    pub fn has_files(&self, service: Service<'_>) -> bool {
        self.paths(&recorded(service)).any(|path| path.symlink_metadata().is_ok())
    }
    /// Closed now, and no run of the service is left. Changes no file.
    pub async fn halt(&self, service: Service<'_>) -> Result<()> {
        self.stop(&recorded(service)).await.map(drop)
    }
    /// In one command: a service that is stopped alone comes back with the next
    /// connection, and without its file a socket does not end its service. Gives
    /// whether systemd still knows one of them.
    async fn stop(&self, names: &Names) -> Result<bool> {
        if !self.booted {
            return Ok(false);
        }
        let [socket, service, timer] = names.all();
        let doing = format!("stop {socket}");
        let mut rounds = 0;
        loop {
            self.run(&["stop", socket, service, timer]).await.map_err(|error| failed(&doing, error))?;
            let shown = self.show(names).await?;
            if shown.iter().all(Shown::is_off) {
                return Ok(shown.iter().any(|unit| unit.loaded));
            }
            // Another command, or the timer that opens the address again, came
            // between the two.
            rounds += 1;
            if rounds == 3 {
                let states: Vec<&str> = shown.iter().map(|unit| unit.active.as_str()).collect();
                return Err(failed(&doing, format!("its units are {}", states.join(", "))));
            }
        }
    }
    /// Its links and unit files, wherever they can be.
    fn paths(&self, names: &Names) -> impl Iterator<Item = PathBuf> {
        let links = [
            self.config.join("sockets.target.wants").join(&names.socket),
            self.config.join("default.target.wants").join(&names.service),
        ];
        let files = [&self.config, &self.runtime].into_iter().flat_map(|folder| names.all().map(|name| folder.join(name)));
        links.into_iter().chain(files)
    }
    /// `halt`, and then nothing opens it again, no timer and no login.
    /// Lifecycle lock held.
    pub async fn close(&self, service: Service<'_>) -> Result<()> {
        self.close_units(&recorded(service)).await
    }
    async fn close_units(&self, names: &Names) -> Result<()> {
        // While the files are there: without them ExecStopPost is not run.
        let mut known = self.stop(names).await?;
        // By hand and not with `disable`, which needs the files, and the user
        // can have removed them.
        for path in self.paths(names) {
            match fs::remove_file(&path) {
                Ok(()) => known = true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(failed(&format!("remove {}", path.display()), error)),
            }
        }
        if known && self.booted {
            self.systemctl("reload the units", &["daemon-reload"]).await?;
            let _ = self.run(&["reset-failed", &names.socket, &names.service]).await;
        }
        Ok(())
    }

    /// For `vm list` (requirement 5.6): lists the units of this home first;
    /// closes each whose service is not there, under its lifecycle lock, which
    /// is only tried, and after its definition was looked for again. One that
    /// cannot be read is there.
    pub async fn sweep(&self, store: &Store) -> Result<()> {
        let home = store.home.to_string();
        let mut names = BTreeSet::new();
        let wants = ["sockets.target.wants", "default.target.wants"].map(|folder| self.config.join(folder));
        for folder in [&self.runtime, &self.config, &wants[0], &wants[1]] {
            let entries = match fs::read_dir(folder) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                entries => entries.map_err(|error| failed(&format!("list {}", folder.display()), error))?,
            };
            let files = entries.filter_map(|entry| entry.ok()?.file_name().into_string().ok());
            names.extend(files.filter_map(|file| Names::service_of(&home, &file).map(str::to_owned)));
        }
        for name in names {
            let Ok(service) = store.service(&name) else { continue };
            if service.is_registered()? {
                continue;
            }
            // Held: a registration that opens it just now, or a deletion.
            let Some(_lifecycle) = store.try_lock(LockName::Lifecycle(name.clone()))? else { continue };
            if !service.is_registered()? {
                self.close_units(&Names::new(&home, &name)).await?;
            }
        }
        Ok(())
    }

    /// Without a connection to the address and without waking. Reads only.
    pub async fn seen(&self, service: Service<'_>, spec: &Spec) -> Result<Seen> {
        let names = recorded(service);
        let there = [&self.runtime, &self.config].iter().any(|folder| folder.join(&names.socket).exists());
        if !self.booted {
            return Ok(if there { Seen::Lost("this computer was started without systemd".into()) } else { Seen::Closed });
        }
        let shown = tokio::time::timeout(Duration::from_secs(2), self.show(&names)).await;
        let [socket, run, timer] =
            shown.map_err(|_| failed("ask the systemd user manager", "no answer within 2 s"))??;
        if !there && socket.is_off() && run.is_off() {
            return Ok(Seen::Closed);
        }
        if socket.active != "active" || !self.listens(spec.listen, &service.dir().join("mesh.sock")) {
            let why = match socket.active.as_str() {
                "active" => "systemd says that the address is open, and nobody listens there".to_owned(),
                _ if socket.result.is_empty() || socket.result == "success" => "the address is closed".to_owned(),
                _ => format!("systemd closed the address: {}", socket.result),
            };
            let again = if timer.active == "active" { "; it is opened again within 10 s" } else { "" };
            return Ok(Seen::Lost(why + again));
        }
        Ok(Seen::Open(match run.active.as_str() {
            _ if run.job => Run::Changing,
            "inactive" | "failed" => Run::Asleep,
            "active" => match status_of(&service.dir()).await {
                None => Run::Silent,
                // A run that holds a refusal, or has not begun.
                Some(report) if report.state.is_empty() => Run::Asleep,
                Some(report) => Run::On(report),
            },
            _ => Run::Changing,
        }))
    }
    /// `Some`: linger, for requirements 14.6 and 14.9.
    pub async fn linger(&self) -> Option<bool> {
        let output = (self.call)("loginctl", vec!["show-user".into(), "--property=Linger".into(), user()]).await.ok()?;
        match String::from_utf8_lossy(&output.stdout).trim() {
            "Linger=yes" => Some(true),
            "Linger=no" => Some(false),
            _ => None,
        }
    }
}
/// Under the home that the units were made with, which is not that of now when
/// the machine-id has changed.
fn recorded(service: Service<'_>) -> Names {
    let home = service.recorded().ok().flatten().map(|holdings| holdings.home);
    // It becomes part of a path.
    let home = home.filter(|home| !home.is_empty() && home.bytes().all(|byte| byte.is_ascii_hexdigit()));
    Names::new(&home.unwrap_or_else(|| service.store.home.to_string()), service.name)
}
/// Whole or not at all. Not by `private_files`, which refuses a folder that a
/// group can write, as ~/.config is on some computers; there is no secret here.
fn put(path: &Path, text: &str) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // systemd reads no file whose name begins with a dot. One that a crash left
    // is removed: only one command at a time has the lifecycle lock. It is not
    // written over, since a link there names a file of somebody else.
    let new = path.with_file_name(format!(".{name}.new"));
    match fs::remove_file(&new) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&new)?;
    io::Write::write_all(&mut file, text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&new, path)
}
fn is_socket(_file: &fs::Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::FileTypeExt::is_socket(&_file.file_type());
    #[cfg(windows)]
    false
}
fn is_of_this_user(_path: &Path) -> bool {
    #[cfg(unix)]
    return _path.metadata().is_ok_and(|found| std::os::unix::fs::MetadataExt::uid(&found).to_string() == user());
    #[cfg(windows)]
    false
}
/// The number of this user, "" on Windows.
fn user() -> String {
    #[cfg(unix)]
    // SAFETY: it has no argument and cannot fail.
    return unsafe { libc::geteuid() }.to_string();
    #[cfg(windows)]
    String::new()
}
/// /proc/net/tcp or tcp6: the address as the words of the kernel in the byte
/// order of this computer, a colon and the port; state 0A listens.
fn tcp_listens(table: &str, address: SocketAddr) -> bool {
    let bytes = match address {
        SocketAddr::V4(address) => address.ip().octets().to_vec(),
        SocketAddr::V6(address) => address.ip().octets().to_vec(),
    };
    let words = bytes.as_chunks().0.iter().map(|word| u32::from_ne_bytes(*word));
    let local = words.map(|word| format!("{word:08X}")).collect::<String>() + &format!(":{:04X}", address.port());
    table.lines().any(|line| {
        let mut fields = line.split_ascii_whitespace().skip(1);
        fields.next() == Some(&local) && fields.nth(1) == Some("0A")
    })
}
/// /proc/net/unix: the path is the rest of the line after seven fields, and may
/// have spaces. `__SO_ACCEPTCON` (0x10000) of the flags: it listens.
fn unix_listens(table: &[u8], path: &Path) -> bool {
    table.split(|byte| *byte == b'\n').any(|line| {
        let mut rest = line;
        let mut fields = [&b""[..]; 7];
        for field in &mut fields {
            rest = rest.trim_ascii_start();
            let end = rest.iter().position(|byte| *byte == b' ').unwrap_or(rest.len());
            (*field, rest) = rest.split_at(end);
        }
        let flags = std::str::from_utf8(fields[3]).ok().and_then(|flags| u32::from_str_radix(flags, 16).ok());
        rest.strip_prefix(b" ") == Some(path.as_os_str().as_encoded_bytes())
            && flags.is_some_and(|flags| flags & 0x10000 != 0)
    })
}


/// Ends a run without the wait that every other end has, see `units`.
const AGREED: i32 = 10;

/// `hamn service-run <name>`: exit code 10 for `End::Over` and `End::Stopped`,
/// 1 otherwise.
pub fn service_run(name: &str) -> i32 {
    finish(async {
        Ok(match run(name).await? {
            End::Over | End::Stopped => AGREED,
            End::Unconfirmed => 1,
        })
    })
}
/// `hamn service-clean <name>`, ExecStopPost: `wake::clean` within 20 s. Waits
/// for no lock, since `vm stop` holds it and waits for this; tries it once, and
/// removes probes only when it got it. 0 after a success, 1 otherwise.
pub fn service_clean(name: &str) -> i32 {
    finish(async {
        let context = context(name)?;
        let lifecycle = context.store.try_lock(LockName::Lifecycle(name.to_owned()))?;
        let probes = if lifecycle.is_some() { Probes::Remove } else { Probes::Leave };
        clean(&context, probes).await.map(|()| 0)
    })
}
async fn clean(context: &Context, probes: Probes) -> Result<()> {
    let cleaned = wake::clean(context, GRACE, Duration::from_secs(15), probes);
    let cleaned = tokio::time::timeout(Duration::from_secs(20), cleaned).await;
    let cleaned = cleaned
        .unwrap_or_else(|_| Err(failed(&format!("clean up service {}", context.name), "the engine took more than 20 s")));
    // An engine can repeat what it was given, and the journal keeps it.
    cleaned.map_err(|failure| Failure { message: switch::without_secrets(context.service(), &failure.message), ..failure })
}
fn context(name: &str) -> Result<Context> {
    let store = Arc::new(Store::open()?);
    store.service(name)?;
    Ok(Context { mesh: Mesh::Sockets(store.clone()), store, engines: Engines::default(), name: name.to_owned(), making: Default::default() })
}
#[cfg(windows)]
async fn run(_: &str) -> Result<End> {
    Err(failed("run a service", "there is no systemd on Windows"))
}
#[cfg(unix)]
async fn run(name: &str) -> Result<End> {
    let doing = format!("run service {name}");
    let context = context(name)?;
    let mut listener = Listener::inherited().map_err(|error| failed(&doing, error))?;
    // With a definition that cannot be read the driver fails, which it tells
    // whoever waits; ended here, the connections would wake one run after another.
    if let Ok(spec) = context.service().spec() {
        let spec = spec.ok_or_else(|| switch::missing(name))?;
        listener.is_for(spec.listen).map_err(|error| failed(&doing, error))?;
    }

    let stop = told_to_stop()?;
    let (status, now) = tokio::sync::watch::channel(Status::default());
    let socket = context.service().dir().join("run.sock");
    let report = move || {
        let now = now.borrow().clone();
        async move { driver::report(&now).await }
    };
    // Without it the service runs as well, only `vm status` cannot tell more.
    let answers = answers(&socket, name.to_owned(), report)
        .inspect_err(|error| eprintln!("hamn: cannot open {}: {error}", socket.display()));
    let end = driver::run(context, &mut listener, &driver::LIMITS, &status, &stop).await;
    if answers.is_ok() {
        let _ = fs::remove_file(&socket);
    }
    Ok(end)
}

/// Answers `status` of this service on `socket` until it is dropped. The file of
/// a run that was killed can be there: systemd starts one at a time.
#[cfg(unix)]
fn answers<F>(
    socket: &Path,
    name: String,
    report: impl Fn() -> F + Clone + Send + Sync + 'static,
) -> io::Result<tokio::task::JoinSet<()>>
where
    F: Future<Output = driver::Report> + Send + 'static,
{
    let door = Door::open(socket)?;
    let mut task = tokio::task::JoinSet::new();
    task.spawn(address::answers(door, 16, CancellationToken::new(), move |command| {
        let (name, report) = (name.clone(), report.clone());
        async move {
            match command {
                Command::Status { service } if service == name => Ok(json!(report().await)),
                _ => Err(Failure::new("unsupportedOperation", "a run answers only the status of its service")),
            }
        }
    }));
    Ok(task)
}

#[cfg(all(test, unix))]
pub mod tests {
    use super::{
        super::store::{Holdings, TestHome},
        *,
    };
    use std::{
        os::unix::{net::UnixListener, process::ExitStatusExt},
        process::ExitStatus,
        sync::Mutex,
    };

    fn spec(change: impl Fn(&str) -> String) -> Spec {
        let home = TestHome::new(&format!("spec{:?}", std::thread::current().id()).replace(['(', ')'], ""));
        home.add("web", &change(TestHome::CONFIG));
        home.store.service("web").unwrap().spec().unwrap().unwrap()
    }
    fn texts(spec: &Spec) -> [String; 3] {
        let (program, user, mesh) = ("/usr/local/bin/hamn", "/home/me", "/home/me/.hamn/web/mesh.sock");
        let units = units("web", "0a1b", spec, Path::new(program), Path::new(user), Path::new(mesh)).unwrap();
        assert_eq!(
            units.each_ref().map(|unit| unit.name.as_str()),
            ["hamn-0a1b-web.socket", "hamn-0a1b-web.service", "hamn-0a1b-web-reopen.timer"]
        );
        units.map(|unit| unit.text)
    }

    /// Row 17-21; the texts are those of design 17.5.
    #[test]
    fn units_are_those_of_the_design() {
        let [socket, service, timer] = texts(&spec(|text| text.replace("18080", "8080")));
        assert_eq!(
            socket,
            "[Unit]
Description=Hamn service web, address
StartLimitIntervalSec=0
OnFailure=hamn-0a1b-web-reopen.timer

[Socket]
ListenStream=127.0.0.1:8080
ListenStream=/home/me/.hamn/web/mesh.sock
Accept=no
SocketMode=0600
DirectoryMode=0700
RemoveOnStop=yes
Backlog=4096
"
        );
        assert_eq!(
            service,
            r#"[Unit]
Description=Hamn service web
Requires=hamn-0a1b-web.socket
After=hamn-0a1b-web.socket docker.service
StartLimitIntervalSec=10
StartLimitBurst=5

[Service]
Type=exec
ExecStart="/usr/local/bin/hamn" service-run "web"
ExecStopPost=-"/usr/local/bin/hamn" service-clean "web"
ExecStopPost=/bin/sh -c '[ "$$EXIT_CODE/$$EXIT_STATUS" = exited/10 ] || sleep 3'
Environment="HOME=/home/me"
NonBlocking=yes
KillMode=mixed
TimeoutStopSec=30
SuccessExitStatus=10
Restart=no
"#
        );
        assert_eq!(
            timer,
            "[Timer]
OnUnitInactiveSec=10
AccuracySec=1s
RemainAfterElapse=no
Unit=hamn-0a1b-web.socket
"
        );
    }

    #[test]
    fn units_differ_where_the_definition_differs() {
        let [socket, service, timer] = texts(&spec(str::to_owned));
        let without = |text: &str, line: &str| text.replacen(line, "", 1);

        let [bare, same, _] = texts(&spec(|text| without(&without(text, "listen: \"127.0.0.1:18080\"\n"), "protocol: http\n")));
        assert_eq!((bare, same), (without(&socket, "ListenStream=127.0.0.1:18080\n"), service.clone()));

        let [six, _, _] = texts(&spec(|text| text.replace("127.0.0.1:18080", "[::1]:18080")));
        assert_eq!(six, socket.replace("127.0.0.1:18080", "[::1]:18080"));

        let always = service.replace("Restart=no\n", "Restart=always\nRestartSec=3\n");
        let [same, never_sleeps, _] = texts(&spec(|text| without(text, "idleSeconds: 60\n")));
        assert_eq!((same, never_sleeps), (socket.clone(), always.clone()));

        let login = |text: &str| text.replace("cpus: 1\n", "cpus: 1\natLogin: true\n");
        let by_socket = socket + "\n[Install]\nWantedBy=sockets.target\n";
        let [at_login, same, same_timer] = texts(&spec(login));
        assert_eq!((at_login, same, same_timer), (by_socket.clone(), service, timer));
        let [at_login, both, _] = texts(&spec(|text| login(&without(text, "idleSeconds: 60\n"))));
        assert_eq!((at_login, both), (by_socket, always + "\n[Install]\nWantedBy=default.target\n"));
    }

    #[test]
    fn a_path_is_escaped_for_the_place_where_it_stands() {
        assert_eq!(word(r#"/a b/50%/$HOME/"q"\n"#, true).unwrap(), r#""/a b/50%%/$$HOME/\"q\"\\n""#);
        assert_eq!(word(r#"/a b/50%/$HOME/"q"\n"#, false).unwrap(), r#""/a b/50%%/$HOME/\"q\"\\n""#);
        assert_eq!(word("", true).unwrap(), "\"\"");
        for control in ["a\nb", "a\tb", "\0", "a\u{7f}", "\u{85}"] {
            assert_eq!(word(control, true), None, "{control:?}");
        }
        let spec = spec(str::to_owned);
        let units = |program: &str, home: &str, state: &str| {
            let mesh = Path::new(state).join("mesh.sock");
            units("web", "0a", &spec, Path::new(program), Path::new(home), &mesh)
        };
        let [socket, service, _] = units("/opt/a %/hamn", r#"/h "$ \%"#, "/s $x ;%").unwrap();
        assert!(socket.text.contains("\nListenStream=/s $x ;%%/mesh.sock\n"), "{}", socket.text);
        assert!(service.text.contains("\nExecStart=\"/opt/a %%/hamn\" service-run \"web\"\n"), "{}", service.text);
        assert!(service.text.contains("\nEnvironment=\"HOME=/h \\\"$ \\\\%%\"\n"), "{}", service.text);
        for refused in ["/opt/$x/hamn", "/a\"b/hamn", "/a'b/hamn", "/a\\b/hamn", "/a\nb/hamn"] {
            assert!(units(refused, "/h", "/s").is_err_and(|why| why.contains("the path of hamn")), "{refused:?}");
        }
        assert!(units("/opt/hamn", "/h\n", "/s").is_err_and(|why| why.contains("home")));
        for lost in ["/a\"b", "/a'b", "/a\\b", "/é", "/수빈", "/a\nb"] {
            assert!(units("/opt/hamn", "/h", lost).is_err_and(|why| why.contains("systemd loses")), "{lost:?}");
        }
        let foreign = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"/h\xff");
        assert!(super::units("web", "0a", &spec, Path::new("/hamn"), Path::new(foreign), Path::new("/m")).is_err());
    }

    /// A user manager as far as the units of one service need one. It follows the
    /// files, and has what E2 and the probe of 2026-12-24 saw on systemd 255.
    pub struct Fake {
        pub home: TestHome,
        pub manager: Manager,
        state: Arc<Mutex<State>>,
    }
    #[derive(Default)]
    pub struct State {
        calls: Vec<String>,
        /// These calls, counted from 0, fail without an effect.
        pub broken: Vec<usize>,
        pub socket: &'static str,
        pub run: &'static str,
        run_job: bool,
        timer: &'static str,
        result: &'static str,
        outdated: bool,
        /// `start` says yes and opens nothing.
        deaf: bool,
        /// A stop comes back that often with something that began since.
        again: usize,
        linger: &'static str,
    }

    impl Fake {
        pub fn new(label: &str, config: &str) -> Self {
            let home = TestHome::new(label);
            home.add("web", config);
            let program = home.path.join("hamn");
            fs::write(&program, "").unwrap();
            fs::create_dir(home.path.join("net")).unwrap();
            let state = State { socket: "inactive", run: "inactive", timer: "inactive", ..State::default() };
            let state = Arc::new(Mutex::new(state));
            let (runtime, config) = (home.path.join("run"), home.path.join("config"));
            let answers = {
                let (state, folders, net) = (state.clone(), [config.clone(), runtime.clone()], home.path.join("net"));
                move |program: &'static str, arguments: Vec<String>| {
                    let output = state.lock().unwrap().answer(program, &arguments, &folders, &net);
                    Box::pin(async move { Ok(output) }) as Pin<Box<dyn Future<Output = _> + Send>>
                }
            };
            let manager = Manager {
                call: Arc::new(answers),
                runtime,
                config,
                program,
                user_home: home.path.clone(),
                net: home.path.join("net"),
                booted: true,
            };
            Self { home, manager, state }
        }
        pub fn web(&self) -> Service<'_> {
            self.home.store.service("web").unwrap()
        }
        fn spec(&self) -> Spec {
            self.web().spec().unwrap().unwrap()
        }
        pub async fn open(&self) -> Result<()> {
            self.manager.open(self.web(), &self.spec()).await
        }
        pub fn set(&self, change: impl FnOnce(&mut State)) {
            change(&mut self.state.lock().unwrap());
        }
        /// The verbs since the last call of this, without the questions.
        pub fn done(&self) -> Vec<String> {
            let calls = std::mem::take(&mut self.state.lock().unwrap().calls);
            calls.into_iter().filter(|call| !call.starts_with("show")).collect()
        }
        /// Files and links of units, below the folder of this home.
        pub fn files(&self) -> Vec<String> {
            let mut files = Vec::new();
            let mut folders = vec![self.manager.runtime.clone(), self.manager.config.clone()];
            while let Some(folder) = folders.pop() {
                for entry in fs::read_dir(folder).into_iter().flatten() {
                    let path = entry.unwrap().path();
                    if path.symlink_metadata().unwrap().is_dir() {
                        folders.push(path);
                    } else {
                        let path = path.strip_prefix(&self.home.path).unwrap().to_str().unwrap().to_owned();
                        files.push(path.replace(&self.home.store.home.to_string(), "H"));
                    }
                }
            }
            files.sort();
            files
        }
        pub fn is_open(&self) -> bool {
            self.state.lock().unwrap().socket == "active"
        }
        /// The run answers on its socket until this is dropped.
        pub fn answers(&self, state: &str, version: String) -> tokio::task::JoinSet<()> {
            self.reports(driver::Report { state: state.into(), version: Some(version), ..driver::Report::default() })
        }
        pub fn reports(&self, report: driver::Report) -> tokio::task::JoinSet<()> {
            answers(&self.web().dir().join("run.sock"), "web".into(), move || std::future::ready(report.clone())).unwrap()
        }
    }
    impl State {
        fn answer(&mut self, program: &str, arguments: &[String], folders: &[PathBuf], net: &Path) -> Output {
            let number = self.calls.len();
            let words: Vec<&str> = arguments.iter().map(String::as_str).filter(|word| *word != "--user").collect();
            let hash = words.iter().find_map(|word| word.strip_prefix("hamn-")?.split_once('-')).map(|found| found.0);
            let call = words.join(" ").replace(&format!("hamn-{}-", hash.unwrap_or("?")), "");
            self.calls.push(if program == "systemctl" { call } else { program.to_owned() });
            let exit = |code: i32, stdout: String, stderr: &str| Output {
                status: ExitStatus::from_raw(code << 8),
                stdout: stdout.into_bytes(),
                stderr: stderr.as_bytes().to_vec(),
            };
            if self.broken.contains(&number) {
                return exit(1, String::new(), "Failed to connect to bus\n");
            }
            let file = |name: &str| folders.iter().map(|folder| folder.join(name)).find(|path| path.exists());
            match (program, words[0]) {
                ("journalctl", _) => return exit(0, "it broke\nbecause\n".into(), ""),
                ("loginctl", _) => return exit(0, self.linger.into(), ""),
                (_, "show") => {
                    let units = words[2..].iter().zip([self.socket, self.run, self.timer]).map(|(name, active)| {
                        let linked = |target: &str| folders[0].join(target).join(name).is_symlink();
                        format!(
                            "Result={}\nLoadState={}\nActiveState={active}\nUnitFileState={}\nJob={}\nNeedDaemonReload={}\n",
                            if self.result.is_empty() { "success" } else { self.result },
                            if file(name).is_some() || active != "inactive" { "loaded" } else { "not-found" },
                            if linked("sockets.target.wants") || linked("default.target.wants") { "enabled" } else { "" },
                            if self.run_job && name.ends_with(".service") { "7" } else { "" },
                            if self.outdated { "yes" } else { "no" },
                        )
                    });
                    return exit(0, units.collect::<Vec<_>>().join("\n"), "");
                }
                (_, "start") => {
                    let Some(file) = file(words[1]) else { return exit(5, String::new(), "Unit not found.") };
                    if self.deaf {
                        self.socket = "active";
                        return exit(0, String::new(), "");
                    }
                    for line in fs::read_to_string(file).unwrap().lines() {
                        let Some(address) = line.strip_prefix("ListenStream=") else { continue };
                        match address.strip_prefix("127.0.0.1:") {
                            Some(port) => {
                                let port: u16 = port.parse().unwrap();
                                let line = format!("head\n   0: 0100007F:{port:04X} 00000000:0000 0A 0:0 00:0 0 1000\n");
                                fs::write(net.join("tcp"), line).unwrap();
                            }
                            None => {
                                let line = format!("head\n0: 00000002 00000000 00010000 0001 01 71 {address}\n");
                                fs::write(net.join("unix"), line).unwrap();
                            }
                        }
                    }
                    self.socket = "active";
                }
                (_, "stop") => {
                    // Without its file a service is ended without ExecStopPost.
                    assert!(self.socket != "active" || file(words[1]).is_some(), "stopped after its file was removed");
                    if self.socket == "active" {
                        let _ = fs::remove_file(net.join("tcp"));
                        let _ = fs::remove_file(net.join("unix"));
                    }
                    (self.socket, self.run, self.timer, self.run_job) = ("inactive", "inactive", "inactive", false);
                    if self.again > 0 {
                        (self.again, self.socket) = (self.again - 1, "active");
                    }
                    if file(words[1]).is_none() {
                        return exit(5, String::new(), "Unit not loaded.");
                    }
                }
                (_, "enable") => {
                    for name in &words[1..] {
                        let text = fs::read_to_string(folders[0].join(name)).unwrap();
                        let target = text.split_once("WantedBy=").unwrap().1.trim();
                        let wants = folders[0].join(format!("{target}.wants"));
                        fs::create_dir_all(&wants).unwrap();
                        std::os::unix::fs::symlink(folders[0].join(name), wants.join(name)).unwrap();
                    }
                }
                (_, "daemon-reload") => self.outdated = false,
                (_, "reset-failed") => return exit(1, String::new(), "Unit not loaded."),
                (_, "restart") => self.run = "activating",
                _ => panic!("unexpected call {program} {words:?}"),
            }
            exit(0, String::new(), "")
        }
    }
    const STOP: &str = "stop web.socket web.service web-reopen.timer";

    /// A link that is there already names a file of the user.
    #[test]
    fn a_unit_is_not_written_through_a_link() {
        let home = TestHome::new("link");
        let (unit, mine) = (home.path.join("a.socket"), home.path.join("mine"));
        fs::write(&mine, "mine").unwrap();
        std::os::unix::fs::symlink(&mine, home.path.join(".a.socket.new")).unwrap();
        put(&unit, "text").unwrap();
        assert_eq!(fs::read_to_string(&mine).unwrap(), "mine");
        assert!(unit.symlink_metadata().unwrap().is_file());
        assert_eq!(fs::read_to_string(&unit).unwrap(), "text");
        assert!(home.path.join(".a.socket.new").symlink_metadata().is_err());
    }

    /// Nobody writes to a pipe there, and to read it would take for ever.
    #[tokio::test]
    async fn a_pipe_in_the_place_of_a_unit_is_not_read() {
        let fake = Arc::new(Fake::new("pipe", TestHome::CONFIG));
        fake.open().await.unwrap();
        let unit = fake.manager.runtime.join(format!("hamn-{}-web.socket", fake.home.store.home));
        fs::remove_file(&unit).unwrap();
        let path = std::ffi::CString::new(unit.to_str().unwrap()).unwrap();
        // SAFETY: the path ends with a NUL.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let (sender, opened) = std::sync::mpsc::channel();
        let again = fake.clone();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let _ = sender.send(runtime.block_on(again.open()));
        });
        opened.recv_timeout(Duration::from_secs(20)).expect("it waits for the pipe").unwrap();
        assert!(unit.symlink_metadata().unwrap().is_file());
    }

    /// `.all` of no letters is true, and no home has that name.
    #[test]
    fn a_record_without_a_home_has_the_units_of_this_one() {
        let home = TestHome::new("nohome");
        home.add("web", TestHome::CONFIG);
        let service = home.store.service("web").unwrap();
        let there = service.recorded().unwrap().unwrap();
        service.set_first_holdings(&Holdings { home: String::new(), ..there }).unwrap();
        assert_eq!(recorded(service).socket, format!("hamn-{}-web.socket", home.store.home));
    }

    /// The user manager can hold the socket of an engine anywhere.
    #[tokio::test]
    async fn a_socket_of_the_user_is_looked_for_in_both_managers() {
        let home = TestHome::new("holds");
        let socket = home.path.join("docker.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let manager = |of: &'static str| {
            let (asked, socket) = (asked.clone(), socket.clone());
            let call: Call = Arc::new(move |_, arguments| {
                asked.lock().unwrap().push(arguments[0].clone());
                let shown = if arguments[0] == of {
                    format!("Listen={} (Stream)\nSubState=listening\n", socket.display())
                } else {
                    String::new()
                };
                let output = Output { status: ExitStatus::from_raw(0), stdout: shown.into_bytes(), stderr: Vec::new() };
                Box::pin(async move { Ok(output) }) as Pin<Box<dyn Future<Output = _> + Send>>
            });
            Manager { call, runtime: home.path.join("systemd/user"), ..Manager::here() }
        };
        let both = |of| Manager { booted: true, ..manager(of) };
        // No user manager runs, so it holds nothing, and it would not answer.
        assert!(!both("--user").holds(&socket).await.unwrap());
        assert_eq!(std::mem::take(&mut *asked.lock().unwrap()), ["--system"]);
        fs::create_dir_all(home.path.join("systemd")).unwrap();
        fs::write(home.path.join("systemd/private"), "").unwrap();
        assert!(both("--user").holds(&socket).await.unwrap());
        assert!(both("--system").holds(&socket).await.unwrap());
        assert!(!both("--none").holds(&socket).await.unwrap());
        assert_eq!(*asked.lock().unwrap(), ["--system", "--user", "--system", "--system", "--user"]);
    }

    /// Requirement 12.13: it is written to the journal.
    #[tokio::test]
    async fn a_failed_clean_up_says_no_secret() {
        use crate::service::{
            fake_engine::{How, When},
            wake::bench::Bench,
        };
        let bench = Bench::new("s-secret").await;
        bench.add("web", &bench.app, "idleSeconds: 60").await;
        let service = bench.store.service("web").unwrap();
        let config = String::from_utf8(fs::read(service.dir().join("config.yaml")).unwrap()).unwrap();
        let config = config.replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]");
        service.set_config(&config.replace("  rootDisk", "  secrets: {KEY: \"hunter2\"}\n  rootDisk")).unwrap();
        bench.engine.fail("GET /", 1, When::Before, How::Status(500, "no hunter2 today"));
        let failure = clean(&bench.context("web"), Probes::Leave).await.unwrap_err();
        assert!(failure.message.contains("today") && !failure.message.contains("hunter2"), "{}", failure.message);
    }
    const RUNTIME: [&str; 3] = ["run/hamn-H-web-reopen.timer", "run/hamn-H-web.service", "run/hamn-H-web.socket"];

    #[tokio::test]
    async fn an_address_is_opened_once_and_closed_without_a_trace() {
        let fake = Fake::new("open", TestHome::CONFIG);
        fake.open().await.unwrap();
        let first = [STOP, "daemon-reload", "reset-failed web.socket web.service", "start web.socket"];
        assert_eq!(fake.done(), first);
        assert_eq!(fake.files(), RUNTIME);
        assert!(fake.is_open());
        // Again: nothing to do.
        fake.open().await.unwrap();
        assert!(fake.done().is_empty());

        fake.manager.halt(fake.web()).await.unwrap();
        assert_eq!(fake.done(), [STOP]);
        assert_eq!(fake.files(), RUNTIME);
        assert!(!fake.is_open());

        for _ in 0..2 {
            fake.manager.close(fake.web()).await.unwrap();
            assert!(fake.files().is_empty());
        }
        assert_eq!(fake.done(), [STOP, "daemon-reload", "reset-failed web.socket web.service", STOP]);
    }

    /// Whatever differs, the old address is closed while its files are there; the
    /// fake checks that at each stop.
    #[tokio::test]
    async fn what_is_open_otherwise_is_closed_first() {
        let fake = Fake::new("change", TestHome::CONFIG);
        fake.open().await.unwrap();
        fake.done();
        let begins = |calls: Vec<String>| (calls[0].clone(), calls.last().unwrap().clone());
        let anew = (STOP.to_owned(), "start web.socket".to_owned());

        let login = TestHome::CONFIG.replace("idleSeconds: 60\n", "atLogin: true\n");
        fake.web().set_config(&login).unwrap();
        fake.open().await.unwrap();
        let calls = fake.done();
        assert!(calls.contains(&"enable web.socket web.service".to_owned()), "{calls:?}");
        assert_eq!(begins(calls), anew);
        let config = [
            "config/default.target.wants/hamn-H-web.service",
            "config/hamn-H-web-reopen.timer",
            "config/hamn-H-web.service",
            "config/hamn-H-web.socket",
            "config/sockets.target.wants/hamn-H-web.socket",
        ];
        assert_eq!(fake.files(), config);
        fake.open().await.unwrap();
        assert!(fake.done().is_empty());

        // The user disabled it, or systemd has not read the files.
        fs::remove_file(fake.manager.config.join("default.target.wants").join(format!("hamn-{}-web.service", fake.home.store.home))).unwrap();
        fake.open().await.unwrap();
        assert_eq!(begins(fake.done()), anew);
        assert_eq!(fake.files(), config);
        fake.set(|state| state.outdated = true);
        fake.open().await.unwrap();
        assert_eq!(begins(fake.done()), anew);

        // The socket is active, and yet nobody listens (E2).
        fs::remove_file(fake.manager.net.join("tcp")).unwrap();
        fake.open().await.unwrap();
        assert_eq!(begins(fake.done()), anew);

        fake.web().set_config(&TestHome::CONFIG.replace("18080", "18081")).unwrap();
        fake.open().await.unwrap();
        assert_eq!(begins(fake.done()), anew);
        assert_eq!(fake.files(), RUNTIME);
        assert!(fs::read_to_string(fake.manager.net.join("tcp")).unwrap().contains(":46A1 "));
    }

    /// Each call fails once. Then nothing is left, and the next start works.
    #[tokio::test]
    async fn a_manager_that_fails_between_two_calls_leaves_no_unit() {
        let login = TestHome::CONFIG.replace("idleSeconds: 60\n", "atLogin: true\n");
        let mut failures = 0;
        for broken in 0..12 {
            let fake = Fake::new(&format!("nth{broken}"), &login);
            fake.set(|state| state.broken = vec![broken]);
            let opened = fake.open().await;
            let reached = fake.state.lock().unwrap().calls.len() > broken;
            let failed = reached && !fake.state.lock().unwrap().calls[broken].starts_with("reset-failed")
                && !fake.state.lock().unwrap().calls[broken].starts_with("stop");
            assert_eq!(opened.is_err(), failed, "call {broken}: {:?}", fake.state.lock().unwrap().calls);
            if let Err(failure) = opened {
                failures += 1;
                assert_eq!(failure.code, "operationFailed");
                assert!(fake.files().is_empty() && !fake.is_open(), "call {broken}: {:?}", fake.files());
                fake.open().await.unwrap();
            }
            assert!(fake.is_open());
        }
        // Three questions before, daemon-reload, enable and start.
        assert!(failures >= 5, "{failures}");

        // It does not come back: said, and put right by the next command.
        let fake = Fake::new("gone", &login);
        fake.set(|state| state.broken = (5..100).collect());
        assert!(fake.open().await.is_err());
        fake.set(|state| state.broken.clear());
        fake.manager.close(fake.web()).await.unwrap();
        assert!(fake.files().is_empty() && !fake.is_open());
    }

    #[tokio::test]
    async fn what_is_in_the_way_is_named_and_not_removed() {
        let fake = Fake::new("way", TestHome::CONFIG);
        let mesh = fake.web().dir().join("mesh.sock");
        fs::write(&mesh, "mine").unwrap();
        assert!(fake.open().await.unwrap_err().message.contains("mesh.sock"));
        assert_eq!(fs::read_to_string(&mesh).unwrap(), "mine");
        fs::remove_file(&mesh).unwrap();

        // Somebody listens there: only the kernel's table tells.
        let listener = UnixListener::bind(&mesh).unwrap();
        let line = format!("head\n0: 00000002 00000000 00010000 0001 01 71 {}\n", mesh.display());
        fs::write(fake.manager.net.join("unix"), line).unwrap();
        assert!(fake.open().await.unwrap_err().message.contains("mesh.sock"));
        assert!(mesh.exists() && fake.files().is_empty());
        drop(listener);
        fs::remove_file(fake.manager.net.join("unix")).unwrap();
        // The socket file that a crash left is no obstacle.
        fake.open().await.unwrap();
        fake.manager.close(fake.web()).await.unwrap();

        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        fake.web().set_config(&TestHome::CONFIG.replace("18080", &port.to_string())).unwrap();
        fake.set(|state| state.deaf = true);
        let failure = fake.open().await.unwrap_err();
        assert_eq!(failure.message, format!("another program uses 127.0.0.1:{port}; stop it, or change spec.listen"));
        assert!(fake.files().is_empty() && !fake.is_open());
        // Nothing is in the way: the journal knows more.
        drop(taken);
        let failure = fake.open().await.unwrap_err();
        assert!(failure.message.contains("it broke; because"), "{}", failure.message);
        assert!(fake.files().is_empty());
    }

    #[tokio::test]
    async fn an_address_that_cannot_be_opened_is_refused_before_anything_is_written() {
        let fake = Fake::new("refused", TestHome::CONFIG);
        let long = "w".repeat(107 - fake.home.store.root.as_os_str().len() - "//mesh.sock".len() + 1);
        if long.len() <= 63 {
            fake.home.add(&long, TestHome::CONFIG);
            let service = fake.home.store.service(&long).unwrap();
            let failure = fake.manager.open(service, &service.spec().unwrap().unwrap()).await.unwrap_err();
            assert!(failure.message.contains("107"), "{}", failure.message);
        }
        fs::remove_file(&fake.manager.program).unwrap();
        assert!(fake.open().await.unwrap_err().message.contains("replaced"));
        assert!(fake.done().is_empty() && fake.files().is_empty());
    }

    #[tokio::test]
    async fn a_stop_is_over_when_all_three_are_off_and_a_silent_manager_is_no_stop() {
        let fake = Fake::new("halt", TestHome::CONFIG);
        fake.open().await.unwrap();
        fake.done();
        // The timer opened it once more between the stop and the question.
        fake.set(|state| state.again = 1);
        fake.manager.halt(fake.web()).await.unwrap();
        assert_eq!(fake.done(), [STOP, STOP]);
        fake.set(|state| (state.again, state.socket) = (100, "active"));
        let failure = fake.manager.halt(fake.web()).await.unwrap_err();
        assert!(failure.message.contains("active, inactive, inactive"), "{}", failure.message);
        assert_eq!(fake.done().len(), 3);
        fake.set(|state| state.again = 0);

        // Row 17-25: a shell that cannot reach the manager.
        fake.set(|state| state.broken = vec![0, 1]);
        let failure = fake.manager.close(fake.web()).await.unwrap_err();
        assert!(failure.message.contains("Failed to connect to bus"), "{}", failure.message);
        assert_eq!(fake.files(), RUNTIME);
    }

    #[tokio::test]
    async fn a_wake_replaces_the_run_and_does_not_wait() {
        let fake = Fake::new("wake", TestHome::CONFIG);
        fake.open().await.unwrap();
        fake.done();
        fake.manager.wake(fake.web()).await.unwrap();
        assert_eq!(fake.done(), ["reset-failed web.socket web.service", "restart --no-block web.service"]);
        fake.set(|state| state.broken = vec![1]);
        assert!(fake.manager.wake(fake.web()).await.is_err());
    }

    /// Requirement 5.9: another machine-id, and `vm stop` still finds the units.
    #[tokio::test]
    async fn units_of_an_earlier_home_are_closed_by_their_names() {
        let fake = Fake::new("earlier", TestHome::CONFIG);
        fake.open().await.unwrap();
        let old = fake.web().recorded().unwrap().unwrap();
        let store = &fake.home.store;
        fake.web().set_first_holdings(&Holdings { home: "00ff".into(), ..old }).unwrap();
        for name in Names::new(&store.home.to_string(), "web").all() {
            let new = name.replace(&store.home.to_string(), "00ff");
            fs::rename(fake.manager.runtime.join(name), fake.manager.runtime.join(new)).unwrap();
        }
        fake.manager.close(fake.web()).await.unwrap();
        assert!(fake.files().is_empty() && !fake.is_open());
    }

    fn orphan(fake: &Fake, name: &str) {
        fs::create_dir_all(&fake.manager.runtime).unwrap();
        for unit in Names::new(&fake.home.store.home.to_string(), name).all() {
            fs::write(fake.manager.runtime.join(unit), "").unwrap();
        }
    }

    /// Row 16-06.
    #[tokio::test]
    async fn sweep_closes_what_has_no_service_and_nothing_else() {
        let fake = Fake::new("sweep", TestHome::CONFIG);
        fake.open().await.unwrap();
        fake.home.add("broken", "no definition");
        for name in ["gone", "web-reopen", "broken"] {
            orphan(&fake, name);
        }
        fake.home.add("deleted", TestHome::CONFIG);
        fake.home.store.service("deleted").unwrap().set_deleted(true).unwrap();
        orphan(&fake, "deleted");
        for foreign in ["hamn-00ff-web.socket", "other.socket", "hamn-.socket"] {
            fs::write(fake.manager.runtime.join(foreign), "").unwrap();
        }
        // Only a link is left of it.
        let wants = fake.manager.config.join("sockets.target.wants");
        fs::create_dir_all(&wants).unwrap();
        std::os::unix::fs::symlink("/gone", wants.join(format!("hamn-{}-linked.socket", fake.home.store.home))).unwrap();
        // The fake has one state for all, and this one is not of interest here.
        fake.set(|state| state.socket = "inactive");
        fake.manager.sweep(&fake.home.store).await.unwrap();
        let mut left = [&RUNTIME[..], &["run/hamn-00ff-web.socket", "run/other.socket", "run/hamn-.socket"]].concat();
        left.extend(["run/hamn-H-broken-reopen.timer", "run/hamn-H-broken.service", "run/hamn-H-broken.socket"]);
        left.sort();
        assert_eq!(fake.files(), left);
        fake.set(|state| state.calls.clear());
        fake.manager.sweep(&fake.home.store).await.unwrap();
        assert!(fake.state.lock().unwrap().calls.is_empty(), "systemd is asked only for what is to be closed");
    }

    /// Row 16-08: a registration holds the lock, or is there when it is looked
    /// for again.
    #[tokio::test]
    async fn sweep_leaves_a_new_one() {
        let fake = Fake::new("new", TestHome::CONFIG);
        orphan(&fake, "db");
        let files = fake.files();
        let held = fake.home.store.try_lock(LockName::Lifecycle("db".into())).unwrap().unwrap();
        fake.manager.sweep(&fake.home.store).await.unwrap();
        assert_eq!(fake.files(), files);
        fake.home.add("db", TestHome::CONFIG);
        drop(held);
        fake.manager.sweep(&fake.home.store).await.unwrap();
        assert_eq!(fake.files(), files);
    }

    #[tokio::test]
    async fn seen_is_what_systemd_the_kernel_and_the_run_say() {
        let fake = Fake::new("seen", TestHome::CONFIG);
        let seen = async || match fake.manager.seen(fake.web(), &fake.spec()).await.unwrap() {
            Seen::Closed => "closed".to_owned(),
            Seen::Lost(why) => format!("lost: {why}"),
            Seen::Open(Run::Asleep) => "asleep".into(),
            Seen::Open(Run::Changing) => "changing".into(),
            Seen::Open(Run::Silent) => "silent".into(),
            Seen::Open(Run::On(report)) => report.state,
        };
        assert_eq!(seen().await, "closed");
        fake.open().await.unwrap();
        assert_eq!(seen().await, "asleep");
        for (run, job, says) in [
            ("failed", false, "asleep"),
            ("activating", false, "changing"),
            ("deactivating", false, "changing"),
            ("inactive", true, "changing"),
            ("failed", true, "changing"),
            // Nobody answers on run.sock yet.
            ("active", false, "silent"),
        ] {
            fake.set(|state| (state.run, state.run_job) = (run, job));
            assert_eq!(seen().await, says, "{run} {job}");
        }

        // The run itself answers, and only for its own name.
        fake.set(|state| (state.run, state.run_job) = ("active", false));
        let state = Arc::new(Mutex::new("running"));
        let report = {
            let state = state.clone();
            move || {
                let state = state.lock().unwrap().to_string();
                async move { driver::Report { state, ..driver::Report::default() } }
            }
        };
        let socket = fake.web().dir().join("run.sock");
        // Of a run that was killed.
        drop(UnixListener::bind(&socket).unwrap());
        assert_eq!(seen().await, "silent");
        let running = answers(&socket, "web".into(), report).unwrap();
        assert_eq!(seen().await, "running");
        *state.lock().unwrap() = "";
        assert_eq!(seen().await, "asleep");
        for command in [Command::Status { service: "db".into() }, Command::Halt { service: "web".into() }] {
            let stream = tokio::net::UnixStream::connect(&socket).await.unwrap();
            assert_eq!(super::super::address::ask(stream, &command).await.unwrap_err().code, "unsupportedOperation");
        }
        drop(running);

        fs::remove_file(fake.manager.net.join("tcp")).unwrap();
        assert_eq!(seen().await, "lost: systemd says that the address is open, and nobody listens there");
        fake.set(|state| (state.socket, state.result) = ("failed", "trigger-limit-hit"));
        assert_eq!(seen().await, "lost: systemd closed the address: trigger-limit-hit");
        fake.set(|state| state.timer = "active");
        assert_eq!(seen().await, "lost: systemd closed the address: trigger-limit-hit; it is opened again within 10 s");
        // The files are gone and the units are not.
        fake.set(|state| (state.socket, state.result, state.timer) = ("active", "", "inactive"));
        fs::remove_dir_all(&fake.manager.runtime).unwrap();
        assert!(seen().await.starts_with("lost"));
        fake.set(|state| state.broken = (0..100).collect());
        assert!(fake.manager.seen(fake.web(), &fake.spec()).await.is_err());
    }

    /// Started without systemd, as in a container: files can be left of another
    /// start, and nothing runs.
    #[tokio::test]
    async fn without_systemd_only_files_are_left_to_remove() {
        let mut fake = Fake::new("unbooted", TestHome::CONFIG);
        fake.open().await.unwrap();
        fake.set(|state| state.calls.clear());
        fake.manager.booted = false;
        assert!(matches!(fake.manager.seen(fake.web(), &fake.spec()).await.unwrap(), Seen::Lost(_)));
        fake.manager.halt(fake.web()).await.unwrap();
        fake.manager.close(fake.web()).await.unwrap();
        assert!(fake.files().is_empty() && fake.state.lock().unwrap().calls.is_empty());
        assert!(matches!(fake.manager.seen(fake.web(), &fake.spec()).await.unwrap(), Seen::Closed));
    }

    /// As systemd 255 of Ubuntu 24.04 wrote it, but for the names.
    #[test]
    fn a_socket_waits_until_its_service_runs() {
        let shown = |state: &str| {
            format!(
                "Listen=/run/systemd/journal/socket (Datagram)\nListen=/run/systemd/journal/stdout (Stream)\nSubState=running\n\n\
                 Listen=/no/such/docker.sock (Stream)\nSubState={state}\n\n\
                 Listen=/no/such/other.sock (Stream)\nSubState=listening\n"
            )
        };
        for (state, socket, waits) in [
            ("listening", "/no/such/docker.sock", true),
            ("running", "/no/such/docker.sock", false),
            ("dead", "/no/such/docker.sock", false),
            ("listening", "/run/systemd/journal/stdout", false),
            ("listening", "/no/such/docker", false),
        ] {
            assert_eq!(waits_at(&shown(state), Path::new(socket)), waits, "{state} {socket}");
        }
        assert!(!waits_at("", Path::new("/no/such/docker.sock")));
    }

    #[tokio::test]
    async fn linger_is_known_or_not() {
        let fake = Fake::new("linger", TestHome::CONFIG);
        for (text, linger) in [("Linger=yes\n", Some(true)), ("Linger=no\n", Some(false)), ("", None), ("x", None)] {
            fake.set(|state| state.linger = text);
            assert_eq!(fake.manager.linger().await, linger, "{text:?}");
            let opener = super::super::address::Opener::Systemd(fake.manager.clone());
            let hint = super::super::switch::after_a_logout(&opener, &fake.spec()).await;
            assert_eq!(hint.as_ref().map(|hint| hint.contains("loginctl enable-linger")), linger.map(|on| !on), "{hint:?}");
        }
    }

    #[test]
    fn a_manager_that_stops_or_says_nothing_opens_nothing() {
        assert!(Shown::parse("").is_none());
        assert!(Shown::parse("ActiveState=active\n\nActiveState=active\n").is_none());
        assert!(Shown::parse("A=1\n\nB=1\n\nC=1\n").is_none());
        let unit = "LoadState=loaded\nActiveState=inactive\nJob=0\n";
        assert!(Shown::parse(&[unit, unit, unit].join("\n")).unwrap().iter().all(Shown::is_off));
    }

    /// Lines of Linux 6.8.
    #[cfg(target_endian = "little")]
    #[test]
    fn the_tables_of_the_kernel_are_read_for_exactly_one_address() {
        let tcp = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   \
            0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 7409 2 0 100 0 0 10 0\n   \
            1: 0100007F:1F91 0100007F:A000 01 00000000:00000000 00:00000000 00000000  1000        0 7410 2 0 100 0 0 10 0\n   \
            2: 00000000:0016 00000000:0000 0A 00000000:00000000 00:00000000 00000000     0        0 5272 1 0 100 0 0 10 0\n";
        for (address, listens) in [
            ("127.0.0.1:8080", true),
            ("127.0.0.1:8081", false),
            ("127.0.0.1:22", false),
            ("0.0.0.0:22", true),
            ("127.0.0.1:80", false),
        ] {
            assert_eq!(tcp_listens(tcp, address.parse().unwrap()), listens, "{address}");
        }
        let tcp6 = "head\n   0: 00000000000000000000000001000000:1F90 00000000000000000000000000000000:0000 0A 0:0 00:0 0\n";
        assert!(tcp_listens(tcp6, "[::1]:8080".parse().unwrap()));
        assert!(!tcp_listens(tcp6, "[::]:8080".parse().unwrap()));

        let unix = b"Num       RefCount Protocol Flags    Type St Inode Path\n\
            0000000000000000: 00000002 00000000 00010000 0001 01  7133 /h/a b/mesh.sock\n\
            0000000000000000: 00000003 00000000 00000000 0001 03  7134 /h/connected.sock\n\
            0000000000000000: 00000003 00000000 00000000 0001 03 71355\n";
        for (path, listens) in [
            ("/h/a b/mesh.sock", true),
            ("/h/a", false),
            ("b/mesh.sock", false),
            ("/h/connected.sock", false),
            ("", false),
        ] {
            assert_eq!(unix_listens(unix, Path::new(path)), listens, "{path:?}");
        }
    }
}

/// Against the user manager of this computer, with a script in place of hamn.
/// Each test has a home of its own, and so units of its own.
#[cfg(all(test, target_os = "linux"))]
mod live {
    use super::{super::store::TestHome, *};
    use std::{
        io::Read,
        net::TcpStream,
        os::unix::fs::{MetadataExt, PermissionsExt},
        time::Instant,
    };

    /// Writes down what it was started with. A file of HOME says how it behaves.
    const PROGRAM: &str = r#"#!/bin/sh
printf '%s|' "$@" "$HOME" "$LISTEN_FDS" >> "$HOME/calls"
echo >> "$HOME/calls"
if [ "$1" = service-clean ]; then
    [ ! -e "$HOME/slow" ] || sleep 2
    exit 0
fi
[ ! -e "$HOME/quick" ] || exit 10
[ ! -e "$HOME/broken" ] || exit 1
trap 'exit 10' TERM
while :; do sleep 0.05; done
"#;

    struct Live {
        home: TestHome,
        manager: Manager,
        port: u16,
        _program: TestHome,
    }
    impl Live {
        /// `label` can have what a unit file has to escape. The program lies
        /// elsewhere, since its own path may have less.
        async fn new(label: &str, change: impl Fn(&str) -> String) -> Self {
            static NUMBER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let number = NUMBER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (home, program) = (TestHome::new(label), TestHome::new(&format!("prog %n é;& {number}")));
            let path = program.path.join("hamn");
            fs::write(&path, PROGRAM).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            home.add("web", &change(&TestHome::CONFIG.replace("18080", &port.to_string())));
            let found = Manager::find().await.unwrap().expect("systemd");
            let manager = Manager { program: path, user_home: home.path.clone(), ..found };
            Self { home, manager, port, _program: program }
        }
        fn web(&self) -> Service<'_> {
            self.home.store.service("web").unwrap()
        }
        fn names(&self) -> Names {
            recorded(self.web())
        }
        async fn open(&self) -> Result<()> {
            self.manager.open(self.web(), &self.web().spec()?.unwrap()).await
        }
        async fn seen(&self) -> String {
            match self.manager.seen(self.web(), &self.web().spec().unwrap().unwrap()).await.unwrap() {
                Seen::Closed => "closed".into(),
                Seen::Lost(why) => format!("lost: {why}"),
                Seen::Open(Run::Asleep) => "asleep".into(),
                Seen::Open(Run::Changing) => "changing".into(),
                Seen::Open(Run::Silent) => "silent".into(),
                Seen::Open(Run::On(report)) => report.state,
            }
        }
        async fn until(&self, what: &str, seconds: u64, mut is_so: impl AsyncFnMut(&Self) -> bool) {
            let start = Instant::now();
            while !is_so(self).await {
                assert!(start.elapsed().as_secs() < seconds, "{what}: {}; {:?}", self.seen().await, self.calls());
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        fn mark(&self, behaviour: &str, on: bool) {
            let path = self.home.path.join(behaviour);
            if on { fs::write(path, "").unwrap() } else { fs::remove_file(path).unwrap() }
        }
        fn calls(&self) -> Vec<String> {
            let text = fs::read_to_string(self.home.path.join("calls")).unwrap_or_default();
            let end = format!("|web|{}|", self.home.path.display());
            // What systemd leaves in the environment of ExecStopPost is not of
            // interest.
            text.lines().map(|line| line.replacen(&end, "|", 1).replace("clean||", "clean|")).collect()
        }
        fn count(&self, mode: &str) -> usize {
            self.calls().iter().filter(|call| call.starts_with(mode)).count()
        }
        fn connect(&self) -> io::Result<TcpStream> {
            TcpStream::connect(("127.0.0.1", self.port))
        }
        fn files(&self) -> Vec<PathBuf> {
            let names = self.names();
            let (runtime, config) = (&self.manager.runtime, &self.manager.config);
            let links = [
                config.join("sockets.target.wants").join(&names.socket),
                config.join("default.target.wants").join(&names.service),
            ];
            let files = [runtime, config].into_iter().flat_map(|folder| names.all().map(|name| folder.join(name)));
            files.chain(links).filter(|path| path.symlink_metadata().is_ok()).collect()
        }
        async fn is_unknown_to_systemd(&self) -> bool {
            self.manager.show(&self.names()).await.unwrap().iter().all(|unit| !unit.loaded)
        }
    }
    impl Drop for Live {
        fn drop(&mut self) {
            let systemctl = |arguments: &[&str]| {
                let runtime = self.manager.runtime.ancestors().nth(2).unwrap();
                let mut command = std::process::Command::new("systemctl");
                let _ = command.arg("--user").args(arguments).env("XDG_RUNTIME_DIR", runtime).output();
            };
            systemctl(&[&["stop"][..], &self.names().all()].concat());
            for file in self.files() {
                let _ = fs::remove_file(file);
            }
            systemctl(&["daemon-reload"]);
            systemctl(&[&["reset-failed"][..], &self.names().all()].concat());
        }
    }

    #[tokio::test]
    #[ignore = "needs a systemd user manager"]
    async fn opens_wakes_halts_and_closes_in_a_home_with_odd_letters() {
        let live = Live::new("live %n $HOME ;&", str::to_owned).await;
        assert_eq!(live.seen().await, "closed");
        live.open().await.unwrap();
        assert_eq!((live.seen().await.as_str(), live.calls().len()), ("asleep", 0));
        let mesh = live.web().dir().join("mesh.sock");
        let made = fs::metadata(&mesh).unwrap();
        assert_eq!(made.permissions().mode() & 0o777, 0o600);
        let verified = std::process::Command::new("systemd-analyze")
            .args(["--user", "verify"])
            .args(live.names().all().map(|name| live.manager.runtime.join(name)))
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&verified.stderr).into_owned();
        assert!(verified.status.success() && !said.contains(&live.names().service), "{said}");
        // The same once more leaves the socket that is there.
        live.open().await.unwrap();
        assert_eq!(fs::metadata(&mesh).unwrap().ino(), made.ino());

        // A connection wakes it, on both sockets, with the arguments and the
        // home as they are.
        let mut client = live.connect().unwrap();
        live.until("woken", 5, async |live| live.count("service-run") == 1).await;
        assert_eq!(live.calls(), ["service-run|2|"]);
        // A reload for another service changes nothing here.
        live.manager.systemctl("reload", &["daemon-reload"]).await.unwrap();
        assert!(live.manager.listens(None, &mesh) && live.connect().is_ok());
        // Nobody answers on run.sock, and then somebody does.
        assert_eq!(live.seen().await, "silent");
        let report = || async { driver::Report { state: "running".into(), ..driver::Report::default() } };
        let running = answers(&live.web().dir().join("run.sock"), "web".into(), report).unwrap();
        assert_eq!(live.seen().await, "running");
        drop(running);

        // A wake ends this run, cleans, and begins another.
        live.mark("slow", true);
        live.manager.wake(live.web()).await.unwrap();
        live.until("cleaned", 5, async |live| live.count("service-clean") == 1).await;
        assert_eq!(live.seen().await, "changing");
        live.until("woken again", 6, async |live| live.count("service-run") == 2).await;
        live.mark("slow", false);

        live.manager.halt(live.web()).await.unwrap();
        // The clean-up was part of the stop.
        assert_eq!(live.calls().iter().map(|call| &call[..11]).collect::<Vec<_>>(), [
            "service-run", "service-cle", "service-run", "service-cle"
        ]);
        assert_eq!(live.connect().unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
        assert_eq!(live.files().len(), 3);
        assert!(!mesh.exists());
        assert!(live.seen().await.starts_with("lost: the address is closed"));
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        // It waited in the queue of the socket, which is gone.
        assert!(!matches!(client.read(&mut [0; 1]), Ok(1..)));

        live.open().await.unwrap();
        assert_eq!(live.seen().await, "asleep");
        live.manager.close(live.web()).await.unwrap();
        live.manager.close(live.web()).await.unwrap();
        assert!(live.files().is_empty() && live.is_unknown_to_systemd().await);
        assert_eq!(live.seen().await, "closed");
        assert_eq!(live.count("service-run"), 2);
    }

    /// Row 17-27, and a mesh socket that systemd would take from its owner.
    #[tokio::test]
    #[ignore = "needs a systemd user manager"]
    async fn an_address_in_use_is_named_and_leaves_no_unit() {
        let live = Live::new("taken", str::to_owned).await;
        let other = std::net::TcpListener::bind(("127.0.0.1", live.port)).unwrap();
        let failure = live.open().await.unwrap_err();
        let expected = format!("another program uses 127.0.0.1:{}; stop it, or change spec.listen", live.port);
        assert_eq!(failure.message, expected);
        assert!(live.files().is_empty() && live.is_unknown_to_systemd().await);
        drop(other);
        let mesh = live.web().dir().join("mesh.sock");
        let theirs = std::os::unix::net::UnixListener::bind(&mesh).unwrap();
        assert!(live.open().await.unwrap_err().message.contains("mesh.sock is there already"));
        assert!(std::os::unix::net::UnixStream::connect(&mesh).is_ok() && live.files().is_empty());
        drop(theirs);
        live.open().await.unwrap();
        assert_eq!(live.seen().await, "asleep");

        // The reason of a failure that is not the address: from the journal.
        live.manager.close(live.web()).await.unwrap();
        fs::set_permissions(live.web().dir(), fs::Permissions::from_mode(0o500)).unwrap();
        let failure = live.open().await.unwrap_err();
        fs::set_permissions(live.web().dir(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(failure.message.contains("Permission denied"), "{}", failure.message);
        assert!(live.files().is_empty());
    }

    /// Row 17-21, and unit files that the user removed.
    #[tokio::test]
    #[ignore = "needs a systemd user manager"]
    async fn a_changed_definition_moves_the_address_and_the_files() {
        let live = Live::new("moved", str::to_owned).await;
        let first = live.web().config().unwrap().unwrap();
        live.open().await.unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let login = first.replace("idleSeconds: 60\n", "atLogin: true\n");
        live.web().set_config(&login.replace(&live.port.to_string(), &port.to_string())).unwrap();
        live.open().await.unwrap();
        assert_eq!(live.connect().unwrap_err().kind(), io::ErrorKind::ConnectionRefused);
        assert!(live.manager.listens(Some(Listen { ipv6: false, port }), &live.web().dir().join("mesh.sock")));
        let files = live.files();
        assert_eq!(files.len(), 5, "{files:?}");
        assert!(files.iter().all(|file| file.starts_with(&live.manager.config)));
        let [socket, run, _] = live.manager.show(&live.names()).await.unwrap();
        assert!(socket.enabled && run.enabled && run.active == "inactive");

        live.web().set_config(&first).unwrap();
        live.open().await.unwrap();
        assert_eq!(live.files().len(), 3);
        assert_eq!(live.seen().await, "asleep");

        // Removed by hand: it still listens, and the next start puts it right.
        for file in live.files() {
            fs::remove_file(file).unwrap();
        }
        assert_eq!(live.seen().await, "asleep");
        live.open().await.unwrap();
        assert_eq!((live.files().len(), live.seen().await.as_str()), (3, "asleep"));
        for file in live.files() {
            fs::remove_file(file).unwrap();
        }
        live.manager.close(live.web()).await.unwrap();
        assert!(live.is_unknown_to_systemd().await && live.connect().is_err());
    }

    /// Row 16-06.
    #[tokio::test]
    #[ignore = "needs a systemd user manager"]
    async fn sweep_closes_the_address_of_a_service_that_is_gone() {
        let live = Live::new("swept", str::to_owned).await;
        live.open().await.unwrap();
        live.manager.sweep(&live.home.store).await.unwrap();
        assert_eq!(live.seen().await, "asleep");
        fs::remove_dir_all(live.web().dir()).unwrap();
        live.manager.sweep(&live.home.store).await.unwrap();
        assert!(live.files().is_empty() && live.is_unknown_to_systemd().await && live.connect().is_err());
    }

    /// Rows 17-07 and 17-08: ends that systemd counts close the address, the
    /// timer opens it again, and not after a stop.
    #[tokio::test]
    #[ignore = "needs a systemd user manager"]
    async fn an_address_that_systemd_closed_is_opened_again_but_not_after_a_stop() {
        let live = Live::new("again", str::to_owned).await;
        live.open().await.unwrap();
        live.mark("quick", true);
        let _waits = live.connect().unwrap();
        let closed = async |live: &Live| {
            live.until("closed by systemd", 10, async |live| live.seen().await.ends_with("again within 10 s")).await
        };
        closed(&live).await;
        live.mark("quick", false);
        live.until("opened again", 15, async |live| live.seen().await == "asleep").await;

        live.mark("quick", true);
        let _waits = live.connect().unwrap();
        closed(&live).await;
        live.manager.halt(live.web()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(12)).await;
        // systemd still tells why it closed the address before the stop.
        let seen = live.seen().await;
        assert!(seen.starts_with("lost: ") && !seen.contains("again within"), "{seen}");
        let shown = live.manager.show(&live.names()).await.unwrap();
        assert!(shown.iter().all(Shown::is_off) && live.connect().is_err());
    }

    /// Each command that opens or closes the address of any service reloads the
    /// units. With several, since OnActiveSec= would begin anew for some only.
    #[tokio::test]
    #[ignore = "needs a systemd user manager"]
    async fn reloads_do_not_put_the_opening_off() {
        let mut all = Vec::new();
        for number in 0..8 {
            all.push(Live::new(&format!("reloads{number}"), str::to_owned).await);
            all[number].open().await.unwrap();
        }
        // Twice, since the timer goes on after it has opened the address.
        for _ in 0..2 {
            for live in &all {
                live.mark("quick", true);
                let _waits = live.connect().unwrap();
                live.until("closed by systemd", 10, async |live| live.seen().await.ends_with("again within 10 s")).await;
                live.mark("quick", false);
            }
            let closed = Instant::now();
            while closed.elapsed().as_secs() < 13 {
                all[0].manager.systemctl("reload", &["daemon-reload"]).await.unwrap();
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            for live in &all {
                assert_eq!(live.seen().await, "asleep");
            }
        }
    }

    /// Requirement 14.3: a program that fails at once does not use up the starts.
    #[tokio::test]
    #[ignore = "needs a systemd user manager"]
    async fn a_run_that_fails_at_once_keeps_the_address() {
        let live = Live::new("brake", str::to_owned).await;
        live.open().await.unwrap();
        live.mark("broken", true);
        let _waits = live.connect().unwrap();
        let start = Instant::now();
        while start.elapsed().as_secs() < 14 {
            assert!(!live.seen().await.starts_with("lost"), "{:?}", live.calls());
            // As a user who tries `vm start` again and again.
            live.manager.wake(live.web()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        assert!((2..=8).contains(&live.count("service-run")), "{:?}", live.calls());
    }

    /// Row 17-14 under systemd: without `idleSeconds` a killed run comes back.
    #[tokio::test]
    #[ignore = "needs a systemd user manager"]
    async fn a_service_that_never_sleeps_comes_back_until_it_is_stopped() {
        let live = Live::new("always", |text| text.replace("idleSeconds: 60\n", "")).await;
        live.open().await.unwrap();
        live.manager.wake(live.web()).await.unwrap();
        live.until("started", 5, async |live| live.count("service-run") == 1).await;
        let service = live.names().service;
        live.manager.systemctl("kill", &["kill", "--signal=KILL", &service]).await.unwrap();
        live.until("back", 12, async |live| live.count("service-run") == 2).await;
        live.manager.halt(live.web()).await.unwrap();
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert_eq!(live.count("service-run"), 2);
    }

    /// Row 17-25. That a shell without XDG_RUNTIME_DIR finds the manager is seen
    /// when this test is started from one.
    #[tokio::test]
    #[ignore = "needs a systemd user manager"]
    async fn the_manager_is_found_or_its_absence_is_a_failure() {
        let live = Live::new("found", str::to_owned).await;
        live.open().await.unwrap();
        let lost = Manager::at(live.home.path.join("no manager"));
        assert!(lost.answers().await.is_err());
        for result in [lost.halt(live.web()).await, lost.close(live.web()).await, lost.wake(live.web()).await] {
            assert_eq!(result.unwrap_err().code, "operationFailed");
        }
        assert!(lost.seen(live.web(), &live.web().spec().unwrap().unwrap()).await.is_err());
        assert_eq!((live.seen().await.as_str(), live.files().len()), ("asleep", 3));
        let name = std::process::Command::new("id").arg("-un").output().unwrap().stdout;
        let lingers = Path::new("/var/lib/systemd/linger").join(String::from_utf8(name).unwrap().trim()).exists();
        assert_eq!(live.manager.linger().await, Some(lingers));
    }
}
