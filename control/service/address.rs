//! Who keeps the address of a service open while it sleeps. The commands know
//! only this file; systemd.rs and resident.rs know nothing of each other.
use super::{
    driver::Report,
    resident::{self, Command},
    spec::Spec,
    store::{Holdings, Kind, LockName, Service, Store},
    systemd,
};
use crate::{
    model::{Failure, Result},
    platform,
};
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::{future::Future, io, path::Path, sync::Arc, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;
#[cfg(windows)]
use {
    super::login,
    crate::docker_context::pipe::{self, PrivatePipe},
    tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer},
};

/// How long a look waits for the process that runs a service.
const LOOK: Duration = Duration::from_millis(300);

#[derive(Clone)]
pub enum Opener {
    Systemd(systemd::Manager),
    Resident(resident::Client),
    /// The process of a test is the resident process.
    #[cfg(test)]
    Here(Arc<resident::Host>),
}
/// What is seen without a connection to the address and without waking.
pub enum Seen {
    /// Neither a unit nor an entry of the open list.
    Closed,
    Open(Run),
    /// It should be open and is not (requirements 13.22, 14.4), with the
    /// reason.
    Lost(String),
}

pub enum Run {
    /// No run, and none was asked for: a connection wakes it.
    Asleep,
    /// One ends or is about to begin: the unit is `activating` or
    /// `deactivating` or has a job.
    Changing,
    /// One is there and does not say what it does: it has just begun, this
    /// computer is busy, or it hangs. It can have connections.
    Silent,
    On(Report),
}

/// From a kind to its opener. A test gives its own, and nothing else is
/// replaced there.
#[derive(Clone, Default)]
pub struct Openers {
    #[cfg(test)]
    pub instead: Option<Opener>,
}
impl Openers {
    /// For a start: the systemd user manager when this computer has one
    /// that answers, else the resident process; a manager that is there and does
    /// not answer: `recorded`, else the resident process. Windows: the latter.
    pub async fn choose(&self, store: &Arc<Store>, recorded: Option<Kind>) -> Result<Opener> {
        #[cfg(test)]
        if let Some(opener) = &self.instead {
            return Ok(opener.clone());
        }
        // Of a home whose sockets systemd loses it is no use.
        let is_kept = !cfg!(windows) && store.root.to_str().is_some_and(systemd::keeps);
        let systemd = if is_kept { systemd::Manager::find().await } else { Ok(None) };
        match systemd {
            Ok(Some(manager)) => Ok(Opener::Systemd(manager)),
            // Two would open the address, and the one that cannot be asked keeps
            // it.
            Err(failure) if recorded == Some(Kind::Systemd) => Err(failure),
            _ => Ok(Opener::Resident(resident::Client::new(store.clone()))),
        }
    }
    /// Those that may have opened this service: the recorded one, which fails
    /// later when it cannot be reached; none when no start was ever recorded and
    /// nothing is open;
    /// every one that can have done it when the record cannot be read or is gone.
    pub fn of(&self, service: Service<'_>, store: &Arc<Store>) -> Vec<Opener> {
        let kinds: Vec<Kind> = match service.recorded() {
            Ok(Some(Holdings { opener: Some(kind), .. })) => vec![kind],
            // Before the first start. An address that is open all the same has one
            // that the record does not name.
            Ok(Some(_)) => {
                let is_listed = resident::listed(store).is_ok_and(|list| list.open.contains_key(service.name));
                let has_units = !cfg!(windows) && systemd::Manager::here().has_files(service);
                let kinds = [(is_listed, Kind::Resident), (has_units, Kind::Systemd)];
                kinds.into_iter().filter_map(|(is_so, kind)| is_so.then_some(kind)).collect()
            }
            Ok(None) if matches!(service.lost_holdings(), Ok(None)) => Vec::new(),
            #[cfg(test)]
            _ if self.instead.is_some() => return self.instead.iter().cloned().collect(),
            // One kind opens it at a time, and a manager that cannot be asked must
            // not keep this address open.
            _ if resident::listed(store).is_ok_and(|list| list.open.contains_key(service.name)) => vec![Kind::Resident],
            _ if cfg!(windows) || systemd::Manager::here().has_nothing(service) => vec![Kind::Resident],
            _ => vec![Kind::Systemd, Kind::Resident],
        };
        let opener = |kind| match kind {
            Kind::Systemd => Opener::Systemd(systemd::Manager::here()),
            Kind::Resident => Opener::Resident(resident::Client::new(store.clone())),
        };
        // A record can name the kind that the test does not give.
        #[cfg(test)]
        if let Some(instead) = &self.instead {
            let given = |kind| if kind == instead.kind() { instead.clone() } else { opener(kind) };
            return kinds.into_iter().map(given).collect();
        }
        kinds.into_iter().map(opener).collect()
    }
    /// Of these services, ends the runs of those that this opener holds and has
    /// none begin again by itself. Gives the names of those that were on, once
    /// they are off or `within` has passed. A failure: it could not be written
    /// down, or the process that holds them was not reached. That would go on to
    /// start them, whatever is written.
    pub async fn rest(&self, store: &Arc<Store>, mut names: Vec<String>, within: Duration) -> Result<Vec<String>> {
        let opener = Opener::Resident(resident::Client::new(store.clone()));
        #[cfg(test)]
        let opener = self.instead.clone().unwrap_or(opener);
        let listed = resident::listed(store)?.open;
        names.retain(|name| listed.contains_key(name));
        if names.is_empty() {
            return Ok(names);
        }
        let is_on = async |name: &String| {
            let status = opener.tell(false, Command::Status { service: name.clone() });
            match tokio::time::timeout(Duration::from_secs(2), status).await {
                Ok(Ok(Some(Ok(answer)))) => answer["state"].as_str().is_some_and(|state| !state.is_empty()),
                // It has not opened it, or there is no process.
                Ok(Ok(_)) => false,
                _ => true,
            }
        };
        let on = join_all(names.iter().map(&is_on)).await;
        resident::change_list(store, |open| {
            for name in &names {
                // One that was closed since stays closed.
                if let Some(entry) = open.get_mut(name) {
                    entry.do_not_wake = true;
                }
            }
        })
        .await?;
        let until = tokio::time::Instant::now() + within;
        let told = join_all(names.iter().map(|name| opener.tell(false, Command::Sync { service: name.clone() })));
        let told = tokio::time::timeout_at(until, told).await.map_err(|_| {
            Failure::new("operationFailed", format!("hamn service-host did not answer in {} s", within.as_secs()))
        })?;
        let mut refusal = None;
        for told in told {
            // As for a definition that cannot be read, whose run ends all the same.
            if let Some(Err(failure)) = told? {
                crate::query_process::report(failure.message.clone());
                refusal = Some(failure);
            }
        }
        let ended = async {
            while join_all(names.iter().map(&is_on)).await.contains(&true) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };
        match (tokio::time::timeout_at(until, ended).await, refusal) {
            (Err(_), Some(failure)) => Err(failure),
            _ => Ok(names.into_iter().zip(on).filter_map(|(name, on)| on.then_some(name)).collect()),
        }
    }
    /// For `vm list` (requirement 5.6): closes what is open for a service that
    /// is not there. Files only, when there is none.
    pub async fn sweep(&self, store: &Arc<Store>) -> Result<()> {
        #[cfg(test)]
        if let Some(opener) = &self.instead {
            return opener.sweep(store).await;
        }
        let resident = Opener::Resident(resident::Client::new(store.clone())).sweep(store).await;
        if cfg!(target_os = "linux") {
            systemd::Manager::here().sweep(store).await?;
        }
        resident
    }
}
impl Opener {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Systemd(_) => Kind::Systemd,
            _ => Kind::Resident,
        }
    }
    /// Requirement 14.7: a process that nothing starts at the login opens nothing
    /// then. On Windows the login of the user starts it.
    pub fn can_open(&self, service: Service<'_>, at_login: bool) -> Result<()> {
        let why = if at_login && cfg!(not(windows)) && matches!(self, Self::Resident(_)) {
            "atLogin needs a systemd user manager, and none opens addresses for this home"
        } else if at_login && !service.store.is_found_at_login() {
            "atLogin needs the home folder of Windows, and HOME names another one"
        } else {
            return Ok(());
        };
        Err(Failure::new("unsupportedOnPlatform", format!("service {}: {why}", service.name)))
    }
    /// The address of `spec`, and no other, is open and wakes the service.
    /// Closes first what differs. On failure nothing is left behind.
    /// Lifecycle lock held. Within 15 s, and as long as a run takes to end that
    /// is on at another address.
    pub async fn open(&self, service: Service<'_>, spec: &Spec) -> Result<()> {
        if let Self::Systemd(manager) = self {
            return manager.open(service, spec).await;
        }
        self.can_open(service, spec.at_login)?;
        let name = || service.name.to_owned();
        // The process reads the list and not the command, so that one that
        // starts later opens the same.
        resident::change_list(service.store, |open| { open.insert(name(), Default::default()); }).await?;
        let opened = match self.ask(true, Command::Sync { service: name() }).await {
            Ok(answer) => answer.map(drop).ok_or_else(|| Failure::new("operationFailed", "no process holds the address")),
            Err(failure) => Err(failure),
        };
        if opened.is_err() {
            resident::change_list(service.store, |open| { open.remove(service.name); }).await?;
            // It can have opened it after nobody waited any more.
            let _ = self.ask(false, Command::Sync { service: name() }).await;
        }
        opened
    }
    /// Runs the service now, connection or not: ends a run that is not ready
    /// and begins one that reads service-start.json. Does not wait for it.
    pub async fn wake(&self, service: Service<'_>) -> Result<()> {
        if let Self::Systemd(manager) = self {
            return manager.wake(service).await;
        }
        let answer = self.ask(true, Command::Wake { service: service.name.to_owned() }).await?;
        answer.map(drop).ok_or_else(|| Failure::new("operationFailed", "no process holds the address"))
    }
    /// Closed now, and no run of the service is left: one that is on is told to
    /// stop and waited for, at most 100 s. Writes nothing, so that it needs no
    /// lock; the lock may be held by the very run that this ends. An opener
    /// that cannot be reached is a failure. Idempotent. As `close`, it uses the
    /// names under `Service::recorded`, also when they are of another home.
    pub async fn halt(&self, service: Service<'_>) -> Result<()> {
        if let Self::Systemd(manager) = self {
            return manager.halt(service).await;
        }
        // Without the process no address of it is open.
        self.ask(false, Command::Halt { service: service.name.to_owned() }).await.map(drop)
    }
    /// `halt`, and then nothing opens it again, no timer and no login: unit
    /// files and the entry of the open list are gone. Lifecycle lock held,
    /// since a later start writes them again. Idempotent.
    pub async fn close(&self, service: Service<'_>) -> Result<()> {
        if let Self::Systemd(manager) = self {
            return manager.close(service).await;
        }
        self.halt(service).await?;
        // Also one that does not count here and now: it can count again for a
        // command of the session that it is of.
        if !service.store.open_list()?.open.contains_key(service.name) {
            return Ok(());
        }
        resident::change_list(service.store, |open| { open.remove(service.name); }).await?;
        self.ask(false, Command::Sync { service: service.name.to_owned() }).await.map(drop)
    }
    /// Within 300 ms for the run, 2 s for systemd. Reads only. A process that is
    /// there and was not heard is a failure: whether it is open is not known.
    pub async fn seen(&self, service: Service<'_>, spec: &Spec) -> Result<Seen> {
        if let Self::Systemd(manager) = self {
            return manager.seen(service, spec).await;
        }
        if !resident::listed(service.store)?.open.contains_key(service.name) {
            return Ok(Seen::Closed);
        }
        let status = self.tell(false, Command::Status { service: service.name.to_owned() });
        Ok(match tokio::time::timeout(LOOK, status).await {
            Ok(Ok(Some(Ok(answer)))) => match serde_json::from_value::<Report>(answer) {
                Ok(report) if report.state.is_empty() => Seen::Open(Run::Asleep),
                Ok(report) => Seen::Open(Run::On(report)),
                Err(_) => Seen::Open(Run::Silent),
            },
            Ok(Ok(None)) => Seen::Lost("hamn service-host has ended, and no connection wakes a service of it".into()),
            Ok(Ok(Some(Err(failure)))) => Seen::Lost(failure.message),
            Ok(Err(failure)) => return Err(failure),
            Err(_) => Seen::Open(Run::Silent),
        })
    }
    /// What a `vm start` has to say of the process that holds the address
    /// (requirement 14.2); nothing of systemd. After `open`.
    pub async fn remarks(&self, service: Service<'_>) -> Vec<String> {
        if let Self::Systemd(_) = self {
            return Vec::new();
        }
        let name = service.name;
        let mut remarks = vec![format!(
            "the process hamn service-host opens the address of service {name}; when it ends, no connection wakes a service until the next vm start"
        )];
        if let Self::Resident(client) = self
            && client.is_tied.load(std::sync::atomic::Ordering::Relaxed)
        {
            remarks.push(
                "Windows did not let hamn service-host start on its own; it can end with the program that ran this command".into(),
            );
        }
        let status = self.ask(false, Command::Status { service: name.to_owned() });
        if let Ok(Ok(Some(answer))) = tokio::time::timeout(Duration::from_secs(2), status).await
            && let Ok(report) = serde_json::from_value::<Report>(answer)
            && report.program != platform::version()
        {
            remarks.push(format!(
                "hamn service-host is still version {}, and this is {}; it ends with the vm stop of the last open service, and the next vm start starts the new one",
                report.program,
                platform::version()
            ));
        }
        remarks
    }
    /// `Openers::sweep` of one kind. Each under its lifecycle lock, which is only
    /// tried: held, a registration opens it just now, or a deletion closes it.
    async fn sweep(&self, store: &Arc<Store>) -> Result<()> {
        if let Self::Systemd(manager) = self {
            return manager.sweep(store).await;
        }
        for name in resident::listed(store)?.open.into_keys() {
            let Ok(service) = store.service(&name) else { continue };
            if service.is_registered()? {
                continue;
            }
            let Some(_lifecycle) = store.try_lock(LockName::Lifecycle(name.clone()))? else { continue };
            if !service.is_registered()? {
                self.close(service).await?;
            }
        }
        // Of a definition that was changed since, or an open list that was removed.
        #[cfg(windows)]
        if login::is_set(store) && login::is_wanted(store, &resident::listed(store)?) == Some(false) {
            resident::change_list(store, |_| {}).await?;
        }
        Ok(())
    }
    /// `None`: the resident process does not run. `start`: then it is started.
    async fn ask(&self, start: bool, command: Command) -> Result<Option<Value>> {
        self.tell(start, command).await?.transpose()
    }
    /// The same. The inner failure is an answer, so the command was heard.
    async fn tell(&self, start: bool, command: Command) -> Result<Option<Result<Value>>> {
        match self {
            Self::Systemd(_) => unreachable!("systemd has no channel"),
            Self::Resident(client) => client.tell(start, command).await,
            #[cfg(test)]
            Self::Here(host) => Ok(Some(host.command(command).await)),
        }
    }
}
/// What the run says on `run.sock` of this folder; `None`: nobody answers yet or
/// any more.
pub async fn status_of(dir: &Path) -> Option<Report> {
    let service = dir.file_name()?.to_str()?.to_owned();
    let look = async {
        let stream = Door::enter(&dir.join("run.sock")).await.ok()?;
        serde_json::from_value(ask(stream, &Command::Status { service }).await.ok()?).ok()
    };
    tokio::time::timeout(LOOK, look).await.ok()?
}

/// Where a process that runs services takes its commands, and only those of this
/// user. Dropped, its file is left.
#[cfg(unix)]
pub struct Door(tokio::net::UnixListener);
#[cfg(unix)]
impl Door {
    /// The caller knows that the process has ended whose socket is there. Any
    /// other file is not of Hamn, and stays.
    pub fn open(path: &Path) -> io::Result<Self> {
        match path.symlink_metadata() {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(found) if std::os::unix::fs::FileTypeExt::is_socket(&found.file_type()) => std::fs::remove_file(path)?,
            Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, "a file that is no socket is there; remove it")),
        }
        let listener = tokio::net::UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
        Ok(Self(listener))
    }
    pub async fn enter(path: &Path) -> io::Result<tokio::net::UnixStream> {
        tokio::net::UnixStream::connect(path).await
    }
    /// `None`: one of another user, or no descriptor is left for the moment.
    async fn next(&mut self) -> Option<tokio::net::UnixStream> {
        let Ok((stream, _)) = self.0.accept().await else {
            tokio::time::sleep(Duration::from_millis(100)).await;
            return None;
        };
        // SAFETY: it has no argument and cannot fail.
        let user = unsafe { libc::geteuid() };
        stream.peer_cred().is_ok_and(|peer| peer.uid() == user).then_some(stream)
    }
}
/// A pipe with one client for each instance. One that waits for the next client is
/// there at all times: without any, the name would be free for another program.
#[cfg(windows)]
pub struct Door {
    pipe: PrivatePipe,
    waits: NamedPipeServer,
}
#[cfg(windows)]
impl Door {
    /// `PermissionDenied` while another process has the name.
    pub fn open(path: &Path) -> io::Result<Self> {
        let (pipe, waits) = PrivatePipe::create_named(path.to_str().ok_or(io::ErrorKind::InvalidInput)?.to_owned())?;
        Ok(Self { pipe, waits })
    }
    /// Any program can make a pipe of this name while no process of ours has it,
    /// so the owner is looked at before anything is told.
    pub async fn enter(path: &Path) -> io::Result<NamedPipeClient> {
        let client = ClientOptions::new().open(path)?;
        if pipe::is_ours(&client)? {
            return Ok(client);
        }
        Err(io::Error::new(io::ErrorKind::PermissionDenied, "the pipe is of another user"))
    }
    async fn next(&mut self) -> Option<NamedPipeServer> {
        // It fails for a client that has gone already.
        if self.waits.connect().await.is_ok()
            && let Ok(next) = self.pipe.instance(false)
        {
            return Some(std::mem::replace(&mut self.waits, next));
        }
        let _ = self.waits.disconnect();
        tokio::time::sleep(Duration::from_millis(100)).await;
        None
    }
}
/// Answers each command until `shut`, `places` at a time, and returns when the
/// last of them has its answer. Dropped, it gives none any more.
pub async fn answers<F>(
    door: Door,
    places: usize,
    shut: CancellationToken,
    body: impl Fn(Command) -> F + Clone + Send + 'static,
) where
    F: Future<Output = Result<Value>> + Send + 'static,
{
    let mut open = tokio::task::JoinSet::new();
    {
        // Closed with this block: nothing new comes in while the last ones end.
        let mut entrance = door;
        while !shut.is_cancelled() {
            while open.try_join_next().is_some() {}
            tokio::select! {
                () = shut.cancelled() => {}
                _ = open.join_next(), if open.len() >= places => {}
                stream = entrance.next(), if open.len() < places => if let Some(stream) = stream {
                    open.spawn(answer(stream, body.clone()));
                },
            }
        }
    }
    while open.join_next().await.is_some() {}
}

/// One line, without its end; a failure for one that is longer than `cap` or
/// has no end.
async fn line(stream: impl AsyncRead + Unpin, cap: u64) -> io::Result<Vec<u8>> {
    let mut line = Vec::new();
    BufReader::new(stream.take(cap + 1)).read_until(b'\n', &mut line).await?;
    match line.pop() {
        Some(b'\n') => Ok(line),
        _ => Err(io::ErrorKind::InvalidData.into()),
    }
}
/// The side of the commands of the channel that `resident::Command` describes:
/// one command and its answer. The caller limits the time.
pub async fn ask(stream: impl AsyncRead + AsyncWrite + Unpin, command: &Command) -> Result<Value> {
    exchange(stream, command).await.unwrap_or_else(|error| {
        Err(Failure::new("operationFailed", format!("no answer from the process of the service: {error}")))
    })
}
/// The outer failure: no answer, so it is not known what became of the command.
pub async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    command: &Command,
) -> io::Result<Result<Value>> {
    let told = json!(command).to_string() + "\n";
    stream.write_all(told.as_bytes()).await?;
    let mut answer: Value = serde_json::from_slice(&line(stream, 64 << 10).await?)?;
    if answer["ok"] == true {
        return Ok(Ok(answer["data"].take()));
    }
    let text = |name: &str| answer["error"][name].as_str().map(str::to_owned);
    Ok(Err(Failure::new(&text("code").unwrap_or("operationFailed".into()), text("message").unwrap_or_default())))
}
/// The other side: 2 s for the command to arrive, one answer. A command that it
/// does not know is `unsupportedOperation`.
pub async fn answer<F>(mut stream: impl AsyncRead + AsyncWrite + Unpin, body: impl FnOnce(Command) -> F)
where
    F: Future<Output = Result<Value>>,
{
    let Ok(Ok(told)) = tokio::time::timeout(Duration::from_secs(2), line(&mut stream, 4 << 10)).await else { return };
    let answer = match serde_json::from_slice(&told) {
        Ok(command) => body(command).await,
        Err(_) => Err(Failure::new("unsupportedOperation", "this version of hamn does not know the command")),
    };
    let answer = match answer {
        Ok(data) => json!({"ok": true, "data": data}),
        Err(failure) => json!({"ok": false, "error": {"code": failure.code, "message": failure.message}}),
    };
    // Who asked may be gone.
    let _ = stream.write_all((answer.to_string() + "\n").as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::{super::store::{Opened, TestHome}, *};

    async fn exchange(told: &[u8], body: impl FnOnce(Command) -> Result<Value>) -> String {
        let (mut mine, theirs) = tokio::io::duplex(8 << 10);
        let told = async {
            let _ = mine.write_all(told).await;
            let mut answer = String::new();
            mine.read_to_string(&mut answer).await.unwrap();
            answer
        };
        tokio::join!(told, answer(theirs, async |command| body(command))).0
    }

    /// The pipe of Windows: private, one name for one process, and there for the
    /// next client while others are served.
    #[cfg(windows)]
    #[tokio::test]
    async fn windows_channel_serves_many_and_has_one_owner() {
        let path = Path::new(r"\\.\pipe\").join(format!("hamn-test-door-{}", std::process::id()));
        assert_eq!(Door::enter(&path).await.err().unwrap().kind(), io::ErrorKind::NotFound);
        let door = Door::open(&path).unwrap();
        assert_eq!(Door::open(&path).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        let shut = CancellationToken::new();
        let echo = |command| async move { Ok(json!(command)) };
        let serving = tokio::spawn(answers(door, 64, shut.clone(), echo));
        // One that says nothing, and one that has gone at once.
        let silent = Door::enter(&path).await.unwrap();
        let clients = (0..40).map(async |number| {
            let command = Command::Status { service: format!("web{number}") };
            loop {
                match Door::enter(&path).await {
                    Ok(stream) => return (ask(stream, &command).await.unwrap(), json!(command)),
                    // All instances have a client, and the next one is being made.
                    Err(error) => assert_eq!(error.raw_os_error(), Some(231), "{error}"),
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let answered = tokio::time::timeout(Duration::from_secs(20), futures_util::future::join_all(clients));
        for (answer, asked) in answered.await.unwrap() {
            assert_eq!(answer, asked);
        }
        drop(silent);
        shut.cancel();
        tokio::time::timeout(Duration::from_secs(20), serving).await.unwrap().unwrap();
        assert!(Door::enter(&path).await.is_err());
        Door::open(&path).unwrap();
    }

    /// Only the socket of a process that has ended is taken away.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_file_in_the_place_of_a_channel_stays() {
        let home = TestHome::new("a-door");
        let path = home.path.join("run.sock");
        std::fs::write(&path, "mine").unwrap();
        let failure = Door::open(&path).err().map(|error| error.to_string()).unwrap_or_default();
        assert_eq!(std::fs::read_to_string(&path).unwrap_or_default(), "mine");
        assert!(failure.contains("remove it"), "{failure}");
        std::fs::remove_file(&path).unwrap();
        drop(Door::open(&path).unwrap());
        assert!(path.exists());
        Door::open(&path).unwrap();
    }

    /// The record does not say who opened it, and the open list does.
    #[tokio::test]
    async fn an_open_service_whose_record_names_no_opener_has_one() {
        let home = TestHome::new("a-unnamed");
        home.add("web", TestHome::CONFIG);
        let (store, service) = (&home.store, home.store.service("web").unwrap());
        let kinds = || Openers::default().of(service, store).iter().map(Opener::kind).collect::<Vec<_>>();
        assert_eq!(service.recorded().unwrap().unwrap().opener, None);
        assert_eq!(kinds(), [], "before the first start");
        resident::change_list(store, |open| { open.insert("web".into(), Opened::default()); }).await.unwrap();
        assert_eq!(kinds(), [Kind::Resident]);
    }

    /// What a restart or a new login has closed goes from the file as well.
    #[tokio::test]
    async fn an_entry_that_does_not_count_is_removed_with_its_service() {
        let home = TestHome::new("a-stale");
        home.add("web", TestHome::CONFIG);
        let store = &home.store;
        resident::change_list(store, |open| { open.insert("web".into(), Opened::default()); }).await.unwrap();
        let before = crate::service::store::OpenList { boot: "another".into(), ..store.open_list().unwrap() };
        store.set_open_list(&before, &store.try_lock(LockName::OpenList).unwrap().unwrap()).unwrap();
        assert!(resident::listed(store).unwrap().open.is_empty());
        let opener = Opener::Resident(resident::Client::new(store.clone()));
        opener.close(store.service("web").unwrap()).await.unwrap();
        assert!(store.open_list().unwrap().open.is_empty());
    }

    /// The list is a file, and one name of it is none that a service can have.
    #[tokio::test]
    async fn a_name_that_no_service_has_does_not_end_a_sweep() {
        let home = TestHome::new("a-sweep");
        let store = &home.store;
        let all = |open: &mut std::collections::BTreeMap<String, Opened>| {
            open.extend(["../x", "gone"].map(|name| (name.to_owned(), Opened::default())));
        };
        resident::change_list(store, all).await.unwrap();
        let opener = Opener::Resident(resident::Client::new(store.clone()));
        opener.sweep(store).await.unwrap();
        assert_eq!(resident::listed(store).unwrap().open.into_keys().collect::<Vec<_>>(), ["../x"]);
    }

    #[tokio::test]
    async fn a_command_and_its_answer_are_one_line_each() {
        let web = || Command::Status { service: "web".into() };
        let told = b"{\"command\":\"status\",\"service\":\"web\"}\n";
        let data = |command| {
            assert_eq!(command, web());
            Ok(json!({"state": "running"}))
        };
        assert_eq!(exchange(told, data).await, "{\"data\":{\"state\":\"running\"},\"ok\":true}\n");
        let refused = |_| Err(Failure::new("conflict", "no"));
        assert_eq!(exchange(told, refused).await, "{\"error\":{\"code\":\"conflict\",\"message\":\"no\"},\"ok\":false}\n");

        let long = [b" ".repeat(4096), told.to_vec()].concat();
        for (told, answered) in [
            (&b"{\"command\":\"dance\",\"service\":\"web\"}\n"[..], true),
            (b"{\"command\":\"status\",\"service\":\"web\",\"more\":1}\n", true),
            (b"x\n", true),
            (b"\n", true),
            (&long, false),
        ] {
            let answer = exchange(told, |_| panic!("obeyed")).await;
            assert_eq!(answer.contains("unsupportedOperation"), answered, "{answer:?}");
            assert_eq!(answer.is_empty(), !answered, "{answer:?}");
        }

        for (body, code) in [(refused as fn(_) -> _, "conflict"), (|_| Ok(Value::Null), "")] {
            let ((mine, theirs), web) = (tokio::io::duplex(64), web());
            let (asked, ()) = tokio::join!(ask(mine, &web), answer(theirs, async |command| body(command)));
            assert_eq!(asked.err().map(|failure| failure.code).unwrap_or_default(), code);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn who_says_nothing_is_let_go_and_an_answer_that_breaks_off_is_a_failure() {
        let (mine, theirs) = tokio::io::duplex(64);
        let start = tokio::time::Instant::now();
        answer(theirs, async |_| panic!("obeyed")).await;
        assert_eq!(start.elapsed().as_secs(), 2);
        drop(mine);
        for text in ["", "{\"ok\":true", "[]\n", "x\n"] {
            let (mine, mut theirs) = tokio::io::duplex(1024);
            theirs.write_all(text.as_bytes()).await.unwrap();
            theirs.shutdown().await.unwrap();
            let failure = ask(mine, &Command::Wake { service: "web".into() }).await.unwrap_err();
            assert_eq!(failure.code, "operationFailed", "{text:?}");
        }
    }

    /// `vm stop` asks who opened it and no other, and both when nobody knows.
    #[test]
    fn who_may_have_opened_a_service_is_what_is_recorded() {
        let home = TestHome::new("openers");
        home.add("web", TestHome::CONFIG);
        let store = home.store.clone();
        let web = store.service("web").unwrap();
        let of = |service| -> Vec<Kind> { Openers::default().of(service, &store).iter().map(Opener::kind).collect() };
        assert_eq!(of(web), []);
        assert_eq!(of(store.service("db").unwrap()), []);
        for kind in [Kind::Systemd, Kind::Resident] {
            web.update_holdings(|holdings| holdings.opener = Some(kind)).unwrap();
            assert_eq!(of(web), [kind]);
        }
        // Damaged, and gone. A manager is asked only where one runs.
        #[cfg(unix)]
        let has_systemd = !systemd::Manager::here().has_nothing(web);
        #[cfg(windows)]
        let has_systemd = false;
        let any = if has_systemd { vec![Kind::Systemd, Kind::Resident] } else { vec![Kind::Resident] };
        crate::private_files::replace(&web.dir().join("service-engine.json"), b"{").unwrap();
        assert_eq!(of(web), any);
        std::fs::remove_file(web.dir().join("service-engine.json")).unwrap();
        assert_eq!(of(web), any);
        let mut list = store.open_list().unwrap();
        list.boot = super::super::clock::boot().unwrap();
        list.open.insert("web".into(), Default::default());
        let held = store.try_lock(super::super::store::LockName::OpenList).unwrap().unwrap();
        store.set_open_list(&list, &held).unwrap();
        assert_eq!(of(web), [Kind::Resident]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn what_a_login_opens_needs_systemd() {
        let home = TestHome::new("login");
        home.add("web", &TestHome::CONFIG.replace("cpus: 1\n", "cpus: 1\natLogin: true\n"));
        let (web, opener) =
            (home.store.service("web").unwrap(), Opener::Resident(resident::Client::new(home.store.clone())));
        let failure = opener.open(web, &web.spec().unwrap().unwrap()).await.unwrap_err();
        assert_eq!(failure.code, "unsupportedOnPlatform", "{}", failure.message);
        assert!(!home.store.root.join(".service-host.json").exists());
    }

    /// The process that would hold the address does not come: the list is as it
    /// was, so no later process opens what this command could not.
    #[tokio::test]
    async fn the_open_list_has_what_is_open_and_a_lost_process_is_told() {
        let home = TestHome::new("resident");
        home.add("web", TestHome::CONFIG);
        let store = home.store.clone();
        let (web, opener) = (store.service("web").unwrap(), Opener::Resident(resident::Client::new(store.clone())));
        let spec = web.spec().unwrap().unwrap();
        assert!(matches!(opener.seen(web, &spec).await.unwrap(), Seen::Closed));
        opener.halt(web).await.unwrap();
        opener.close(web).await.unwrap();
        assert!(!store.root.join(".service-host.json").exists());

        resident::change_list(&store, |open| {
            open.insert("web".into(), Opened::default());
            open.insert("db".into(), Opened { do_not_wake: true });
        })
        .await
        .unwrap();
        assert!(matches!(opener.seen(web, &spec).await.unwrap(), Seen::Lost(_)));
        opener.halt(web).await.unwrap();
        assert!(store.open_list().unwrap().open.contains_key("web"));
        opener.close(web).await.unwrap();
        let open = store.open_list().unwrap().open;
        assert!(!open.contains_key("web") && open["db"].do_not_wake);
    }
}
