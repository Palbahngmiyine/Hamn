//! `hamn service-host`: one process for a home that keeps the addresses of all
//! open services and runs each as a task (design 17.6). The open list on disk
//! is the truth; the channel only says that it changed.
use super::{
    address::{Door, answers, exchange},
    clock,
    driver::{self, End, Status},
    engine::Engines,
    listener::Listener,
    login,
    mesh::Mesh,
    modes,
    objects::{GRACE, Probes},
    policy::{Listen, Listening, MachineLimits},
    spec::Spec,
    store::{LockName, OpenList, Opened, Place, Store},
    switch,
    wake::{self, Context},
};
#[cfg(windows)]
use super::wsl;
use crate::model::{Failure, Result};
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::Duration,
};
#[cfg(windows)]
use std::sync::atomic::Ordering;
use tokio::{
    process::Child,
    sync::{Notify, OwnedMutexGuard, mpsc, watch},
    time::{Instant, sleep, timeout},
};
use tokio_util::sync::CancellationToken;

/// One line of JSON, at most 4 KiB, answered by one line of at most 64 KiB:
/// `{"ok":true,"data":…}` or `{"ok":false,"error":{code,message}}`. The socket
/// is private to the user (0600, SO_PEERCRED; pipe: owner only). `service-run`
/// answers `status` on `<dir>/run.sock` in the same way. Each can be repeated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "camelCase", deny_unknown_fields)]
pub enum Command {
    /// `driver::Report`. Never waits for the engine.
    Status { service: String },
    /// Do what the open list says of this service: open (answers when the
    /// address is bound), close as `Halt`, or `Poke::Rest` for `do_not_wake`.
    Sync { service: String },
    /// `Opener::halt`: the address is closed and the run has ended; the open
    /// list still has the service.
    Halt { service: String },
    /// `Opener::wake`.
    Wake { service: String },
}

/// What a command wants of a service that is open.
pub enum Poke {
    /// `Opener::wake`: a run that is not ready is replaced.
    Wake,
    /// `vm stop <distribution>`: off, and not on again by itself
    /// (requirement 15.9).
    Rest,
}

/// The open list as it counts now. A restart of this computer closes every
/// address, and only what has `atLogin` is opened again by a login (requirement
/// 13.21). A definition that cannot be read closes nothing.
pub fn listed(store: &Store) -> Result<OpenList> {
    let mut list = counted(store, false)?;
    // Without an entry there may be no folder for the lock either.
    if !list.open.is_empty() {
        logged_in_again(store, false, &mut list, clock::session())?;
    }
    Ok(list)
}
/// `begins`: for the process that has just taken `LockName::Host`.
fn counted(store: &Store, begins: bool) -> Result<OpenList> {
    let mut list = store.open_list()?;
    let boot = clock::boot()
        .map_err(|error| Failure::new("operationFailed", format!("cannot tell when this computer started: {error}")))?;
    if !clock::same_boot(&list.boot, &boot) {
        // While a process holds the addresses, this computer did not restart: on
        // Windows it is the clock that was set.
        // Without an entry there may be no folder for the lock either.
        if !list.open.is_empty() && (begins || store.try_lock(LockName::Host)?.is_some()) {
            list.open.retain(|name, _| opens_at_login(store, name));
        }
        list.boot = boot;
    }
    Ok(list)
}
fn opens_at_login(store: &Store, name: &str) -> bool {
    login::opens(store, name).unwrap_or(true)
}
/// The only way to write it.
pub async fn change_list(store: &Store, change: impl FnOnce(&mut BTreeMap<String, Opened>)) -> Result<OpenList> {
    changed(store, false, change).await
}
async fn changed(
    store: &Store,
    begins: bool,
    change: impl FnOnce(&mut BTreeMap<String, Opened>),
) -> Result<OpenList> {
    let held = store.lock(LockName::OpenList, Duration::from_secs(5), &CancellationToken::new()).await?;
    let mut list = counted(store, begins)?;
    logged_in_again(store, begins, &mut list, clock::session())?;
    change(&mut list.open);
    #[cfg(windows)]
    let at_login = login::is_wanted(store, &list);
    // Of the two that a crash can leave, an entry that opens nothing is the
    // harmless one.
    #[cfg(windows)]
    if at_login == Some(true)
        && let Err(failure) = login::set(store, &std::env::current_exe().unwrap_or_default())
        // One that is there serves as before, and a `vm stop` does not fail for it.
        && !login::is_set(store)
    {
        return Err(failure);
    }
    store.set_open_list(&list, &held)?;
    #[cfg(windows)]
    if at_login == Some(false) {
        login::clear(store);
    }
    Ok(list)
}
/// Windows ends the process with the session of the user, and a new login is as
/// a restart (requirement 13.21). Only looked at while there is no process:
/// commands also come from other sessions, as those of ssh are. `begins`: as in
/// `counted`.
fn logged_in_again(store: &Store, begins: bool, list: &mut OpenList, session: Option<String>) -> Result<()> {
    let Some(session) = session.filter(|now| list.session.as_ref() != Some(now)) else { return Ok(()) };
    if !begins && store.try_lock(LockName::Host)?.is_none() {
        return Ok(());
    }
    if list.session.is_some() {
        list.open.retain(|name, _| opens_at_login(store, name));
    }
    list.session = Some(session);
    Ok(())
}

/// The process itself. Also used in a test, without the process.
pub struct Host {
    store: Arc<Store>,
    engines: Engines,
    mesh: Mesh,
    limits: MachineLimits,
    /// Why not, for one that the open list has and that could not be opened.
    open: Mutex<HashMap<String, Result<Open>>>,
    /// Who opens or closes a service waits for the one before: two that open it
    /// would run it twice, and the run that one ends would stop that of the other.
    turns: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Nothing is opened any more.
    ending: CancellationToken,
    /// A command had its answer.
    answered: Notify,
}
struct Open {
    stop: CancellationToken,
    poke: mpsc::UnboundedSender<Poke>,
    status: watch::Receiver<Status>,
    listen: Option<Listen>,
    never_sleeps: bool,
    /// Ends before `stop` only by a panic, and has closed the address then.
    task: tokio::task::JoinHandle<()>,
}
impl Host {
    pub fn new(store: Arc<Store>, engines: Engines, limits: MachineLimits) -> Arc<Self> {
        let mesh = Mesh::Channels(store.clone(), Arc::default());
        Arc::new(Self {
            store,
            engines,
            mesh,
            limits,
            open: Mutex::default(),
            turns: Mutex::default(),
            ending: CancellationToken::new(),
            answered: Notify::new(),
        })
    }
    /// Goes on to its end when nobody waits for the answer any more.
    pub async fn command(self: &Arc<Self>, command: Command) -> Result<Value> {
        match command {
            Command::Status { service } => {
                let status = self.of(&service, |open| open.status.borrow().clone())?;
                Ok(serde_json::to_value(driver::report(&status).await).expect("a report is JSON"))
            }
            Command::Sync { service } => self.sync(&service).await.map(|()| Value::Null),
            Command::Halt { service } => {
                let _turn = self.turn(&service).await?;
                self.close(&service).await;
                Ok(Value::Null)
            }
            Command::Wake { service } => {
                self.of(&service, |open| drop(open.poke.send(Poke::Wake)))?;
                Ok(Value::Null)
            }
        }
    }
    fn of<T>(&self, name: &str, of: impl FnOnce(&Open) -> T) -> Result<T> {
        match self.open.lock().unwrap().get(name) {
            Some(Ok(open)) if !open.task.is_finished() => Ok(of(open)),
            Some(Err(failure)) => Err(failure.clone()),
            _ => {
                let why = format!("hamn service-host does not hold the address of {name}");
                Err(Failure::new("operationFailed", why))
            }
        }
    }
    async fn turn(&self, name: &str) -> Result<OwnedMutexGuard<()>> {
        // One that is open is closed whatever became of its folder.
        if !self.open.lock().unwrap().contains_key(name) {
            self.store.service(name)?;
        }
        let turn = self.turns.lock().unwrap().entry(name.to_owned()).or_default().clone();
        Ok(turn.lock_owned().await)
    }
    /// In its turn. Returns after the run has ended.
    async fn close(&self, name: &str) {
        let open = self.open.lock().unwrap().remove(name);
        if let Mesh::Channels(_, queues) = &self.mesh {
            queues.lock().unwrap().remove(name);
        }
        if let Some(Ok(open)) = open {
            open.stop.cancel();
            let _ = open.task.await;
        }
    }
    async fn close_all(&self) {
        let names: Vec<_> = self.open.lock().unwrap().keys().cloned().collect();
        join_all(names.iter().map(async |name| {
            if let Ok(_turn) = self.turn(name).await {
                self.close(name).await;
            }
        }))
        .await;
    }
    async fn sync(self: &Arc<Self>, name: &str) -> Result<()> {
        let _turn = self.turn(name).await?;
        let Some(entry) = listed(&self.store)?.open.remove(name) else {
            self.close(name).await;
            return Ok(());
        };
        // Whatever became of its definition: a run that went on would turn the
        // distribution on again.
        if entry.do_not_wake && let Ok(poke) = self.of(name, |open| open.poke.clone()) {
            let _ = poke.send(Poke::Rest);
        }
        let spec = self.store.service(name)?.spec()?.ok_or_else(|| switch::missing(name))?;
        let is_so = |open: &Open| open.listen == spec.listen && open.never_sleeps == (spec.idle_ms == 0);
        if self.of(name, is_so).unwrap_or(false) {
            return Ok(());
        }
        self.close(name).await;
        if self.ending.is_cancelled() {
            return Err(Failure::new("operationFailed", "hamn service-host was told to end; repeat the command"));
        }
        #[allow(unused_mut, reason = "Windows only")]
        let mut opened = self.opened(name, &spec, false);
        // An exclusive address can be opened again when the last connection of
        // the listener before is gone, which is after its end.
        #[cfg(windows)]
        for _ in 0..30 {
            if opened.is_ok() {
                break;
            }
            sleep(Duration::from_millis(100)).await;
            opened = self.opened(name, &spec, false);
        }
        let told = opened.as_ref().map(drop).map_err(Failure::clone);
        self.open.lock().unwrap().insert(name.to_owned(), opened);
        told
    }
    /// `left`: an earlier process had it open.
    fn opened(self: &Arc<Self>, name: &str, spec: &Spec, left: bool) -> Result<Open> {
        let (queue, calls) = mpsc::channel(64);
        let listener = Listener::bind(spec.listen, calls)
            .map_err(|error| Failure::new("operationFailed", format!("cannot open the address of {name}: {error}")))?;
        if let Mesh::Channels(_, queues) = &self.mesh {
            queues.lock().unwrap().insert(name.to_owned(), queue);
        }
        let (poke, pokes) = mpsc::unbounded_channel();
        let (sender, status) = watch::channel(Status::default());
        let (stop, never_sleeps) = (CancellationToken::new(), spec.idle_ms == 0);
        let life = keep(self.clone(), self.context(name), listener, pokes, sender, stop.clone(), never_sleeps, left);
        Ok(Open { stop, poke, status, listen: spec.listen, never_sleeps, task: tokio::spawn(life) })
    }
    fn context(&self, name: &str) -> Context {
        Context {
            store: self.store.clone(),
            engines: self.engines.clone(),
            mesh: self.mesh.clone(),
            name: name.to_owned(),
            making: Default::default(),
        }
    }
    /// One that cannot be opened is nobody else's failure: `vm status` tells it,
    /// and what still runs of it is ended all the same.
    async fn open_again(self: &Arc<Self>, name: String) {
        let Ok(turn) = self.turn(&name).await else { return };
        if !self.takes(&name) {
            let host = self.clone();
            tokio::spawn(async move {
                let _ = cleaned(&host.context(&name)).await;
                drop(turn);
                host.take_later(&name).await;
            });
        }
    }
    /// In its turn. Whether what an earlier process had open is open now.
    fn takes(self: &Arc<Self>, name: &str) -> bool {
        let spec = self.store.service(name).and_then(|service| service.spec()?.ok_or_else(|| switch::missing(name)));
        let opened = spec.and_then(|spec| self.opened(name, &spec, true));
        let is_open = opened.is_ok();
        self.open.lock().unwrap().insert(name.to_owned(), opened);
        is_open
    }
    /// The address can be busy for as long as the last connection of the process
    /// before is, or another program has it for a while.
    async fn take_later(self: Arc<Self>, name: &str) {
        for _ in 0..BUSY.as_secs() {
            tokio::select! {
                () = self.ending.cancelled() => return,
                () = sleep(Duration::from_secs(1)) => {}
            }
            let Ok(_turn) = self.turn(name).await else { return };
            // A command has opened or closed it since.
            let still_fails = matches!(self.open.lock().unwrap().get(name), Some(Err(_)));
            // A command that was killed can have closed it in the list only.
            let is_closed = listed(&self.store).is_ok_and(|list| !list.open.contains_key(name));
            if self.ending.is_cancelled() || !still_fails || is_closed || self.takes(name) {
                return;
            }
        }
    }
    /// Opens what the open list has, with `login` only what has `atLogin`, and
    /// answers commands, until the list is empty or `stop` fires: then the runs
    /// have ended, and the list is as it was. `false`: another process does it.
    pub async fn serve(self: Arc<Self>, login: bool, stop: CancellationToken) -> Result<bool> {
        // Who looks whether it is held holds it for a moment.
        let life = match self.store.lock(LockName::Host, Duration::from_secs(2), &stop).await {
            Err(failure) if failure.code == "conflict" => return Ok(false),
            life => life?,
        };
        let path = channel(&self.store);
        let failed =
            |error| Failure::new("operationFailed", format!("cannot open the channel {}: {error}", path.display()));
        let until = Instant::now() + Duration::from_secs(2);
        let door = loop {
            match Door::open(&path) {
                // A process that was killed can lose its lock before its pipe.
                Err(error) if cfg!(windows) && is_denied(&error) && Instant::now() < until => {
                    sleep(Duration::from_millis(50)).await;
                }
                door => break door.map_err(failed)?,
            }
        };
        let opens = |name: &String| !login || opens_at_login(&self.store, name);
        for name in changed(&self.store, true, |open| open.retain(|name, _| opens(name))).await?.open.into_keys() {
            self.open_again(name).await;
        }
        let shut = CancellationToken::new();
        let answers = tokio::spawn(answers(door, 64, shut.clone(), {
            let host = self.clone();
            move |command| {
                let host = host.clone();
                async move {
                    let answer = host.command(command).await;
                    host.answered.notify_one();
                    answer
                }
            }
        }));
        // Under its lock, so that a `vm start` writes its entry before, and is
        // served, or afterwards, and finds no process.
        let list = loop {
            let is_empty = || listed(&self.store).is_ok_and(|list| list.open.is_empty());
            if is_empty()
                && let Ok(held) = self.store.lock(LockName::OpenList, Duration::from_secs(5), &stop).await
                && is_empty()
            {
                break Some(held);
            }
            tokio::select! {
                () = stop.cancelled() => break None,
                () = self.answered.notified() => {}
                // A command that was killed can have taken the last entry away
                // and not said so. One that could not be opened is no address.
                () = sleep(AGAIN), if self.open.lock().unwrap().values().all(Result::is_err) => {}
            }
        };
        self.ending.cancel();
        self.close_all().await;
        shut.cancel();
        let _ = answers.await;
        // What a command was about to open.
        self.close_all().await;
        #[cfg(unix)]
        let _ = std::fs::remove_file(&path);
        drop(life);
        drop(list);
        Ok(true)
    }
}

/// While something of an earlier run may be left, how often it is looked for.
const AGAIN: Duration = Duration::from_secs(10);
/// How long an address that an earlier process had is tried again. Windows can
/// keep that of a closed connection for minutes.
const BUSY: Duration = Duration::from_secs(240);

/// The life of one open service: a run for each connection, wake or, without
/// idleSeconds, at once. `left`: an earlier process had it open, so what may
/// still run is stopped first; connections wait meanwhile. Nothing else of
/// this process starts or cleans this service.
#[allow(clippy::too_many_arguments)]
async fn keep(
    host: Arc<Host>,
    context: Context,
    mut listener: Listener,
    mut pokes: mpsc::UnboundedReceiver<Poke>,
    status: watch::Sender<Status>,
    stop: CancellationToken,
    never_sleeps: bool,
    mut left: bool,
) {
    let mut again = never_sleeps;
    let mut looks_again = false;
    loop {
        if left {
            // Who waits for a start must not take it for one that sleeps: the
            // service has its time to stop.
            status.send_replace(Status { state: "stopping", ..Status::default() });
            (left, looks_again) = match cleaned(&context).await {
                Ok(()) => (false, false),
                Err(failure) => (true, !would_keep_on(&context, &failure)),
            };
        }
        status.send_replace(Status::default());
        if stop.is_cancelled() {
            return;
        }
        // The next run reads what a `vm start` before it has written.
        while let Ok(poke) = pokes.try_recv() {
            again = matches!(poke, Poke::Wake);
        }
        // `vm stop <distribution>` writes it down before it tells it. Only a
        // connection takes it back here; a `vm start` has done so.
        again = again && !rests(&host.store, &context.name);
        if !again {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = listener.next(Listening::Watch) => wakes(&host.store, &context.name).await,
                Some(poke) = pokes.recv() => if matches!(poke, Poke::Rest) { continue },
                () = sleep(AGAIN), if looks_again => continue,
            }
        }
        again = never_sleeps;
        let run = stop.child_token();
        let ended = driver::run(context.clone(), &mut listener, &host.limits, &status, &run);
        tokio::pin!(ended);
        let end = loop {
            tokio::select! {
                end = &mut ended => break end,
                Some(poke) = pokes.recv() => { again = matches!(poke, Poke::Wake); run.cancel() }
            }
        };
        left |= end == End::Unconfirmed;
    }
}
/// What systemd has `service-clean` do between two runs, whether the service is
/// to be closed or not: `vm stop` waits for it. `Err`: something may be left.
async fn cleaned(context: &Context) -> Result<()> {
    let cleaned = async {
        context.making.close();
        context.making.wait().await;
        wake::clean(context, GRACE, Duration::from_secs(15), Probes::Leave).await
    };
    let cleaned = timeout(Duration::from_secs(60), cleaned).await;
    cleaned
        .unwrap_or_else(|_| Err(Failure::new("operationFailed", "the engine took more than 60 s")))
        // An engine can repeat what it was given.
        .map_err(|failure| Failure { message: switch::without_secrets(context.service(), &failure.message), ..failure })
        .inspect_err(|failure| eprintln!("hamn: clean up service {}: {}", context.name, failure.message))
}
/// Whether to look again and again would keep a distribution on for nothing
/// (requirement 15.3): the engine of the service is not there. A distribution in
/// which a container of ours still runs is on for that.
fn would_keep_on(context: &Context, failure: &Failure) -> bool {
    matches!(failure.code.as_str(), "dockerUnreachable" | "conflict")
        && matches!(context.service().place(), Ok(Some(Place::Wsl { .. })))
}
/// `do_not_wake` of the open list.
fn rests(store: &Store, name: &str) -> bool {
    listed(store).is_ok_and(|list| list.open.get(name).is_some_and(|entry| entry.do_not_wake))
}
/// Clears it, when it is set: a connection came.
async fn wakes(store: &Store, name: &str) {
    if !rests(store, name) {
        return;
    }
    let cleared = change_list(store, |open| {
        if let Some(entry) = open.get_mut(name) {
            entry.do_not_wake = false;
        }
    });
    if let Err(failure) = cleared.await {
        eprintln!("hamn: {}", failure.message);
    }
}

fn is_denied(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::PermissionDenied
}
pub fn channel(store: &Store) -> PathBuf {
    if cfg!(windows) {
        return format!(r"\\.\pipe\hamn-{}-service-host", store.home).into();
    }
    store.root.join(".service-host.sock")
}
/// How long a process that runs has to take a command.
const REACH: Duration = Duration::from_secs(5);

/// The commands' side of the channel.
#[derive(Clone)]
pub struct Client {
    store: Arc<Store>,
    /// Which is started as `service-host`.
    pub program: PathBuf,
    /// Windows let it start only as a part of the program that runs this
    /// command, and may end the two together.
    pub is_tied: Arc<AtomicBool>,
}
impl Client {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store, program: std::env::current_exe().unwrap_or_default(), is_tied: Arc::default() }
    }
    /// `None`: no process runs for this home, so none of its addresses is open.
    /// `start`: then one is started. One that runs and does not answer is a
    /// failure. A process that ends just now is waited for.
    pub async fn ask(&self, start: bool, command: Command) -> Result<Option<Value>> {
        self.tell(start, command).await?.transpose()
    }
    /// The same. The inner failure is an answer, so the command was heard.
    pub async fn tell(&self, start: bool, command: Command) -> Result<Option<Result<Value>>> {
        let failed = |why: String| Failure::new("operationFailed", format!("hamn service-host {why}"));
        let path = channel(&self.store);
        let within = match command {
            Command::Status { .. } | Command::Wake { .. } => Duration::from_secs(10),
            // Both can have to wait for the end of a run.
            Command::Sync { .. } | Command::Halt { .. } => Duration::from_secs(100),
        };
        let (mut until, mut broken, mut child) = (Instant::now() + REACH, 0, None::<Child>);
        loop {
            let error = match Door::enter(&path).await {
                Ok(stream) => match timeout(within, exchange(stream, &command)).await {
                    Ok(Ok(answer)) => return Ok(Some(answer)),
                    Ok(Err(error)) => {
                        (broken, until) = (broken + 1, Instant::now() + REACH);
                        error
                    }
                    Err(_) => return Err(failed(format!("did not answer in {} s", within.as_secs()))),
                },
                Err(error) => error,
            };
            // Without this a process that hangs would pass for none.
            let runs = self.store.try_lock(LockName::Host)?.is_none();
            if !runs && !start {
                return Ok(None);
            }
            // `InvalidInput`: no socket can have a path of this length.
            if broken > 3 || Instant::now() >= until || error.kind() == std::io::ErrorKind::InvalidInput {
                return Err(failed(format!("does not answer on {}: {error}", path.display())));
            }
            if !runs {
                let ended = match &mut child {
                    Some(child) => child.try_wait().map_err(|error| failed(error.to_string()))?,
                    None => None,
                };
                match ended.map(|status| (status.code(), status)) {
                    // Another one was there, or had closed the last address.
                    Some((Some(0 | 3), _)) => child = None,
                    Some((_, status)) => return Err(failed(format!("ended ({status}); start it by hand to see why"))),
                    None if child.is_none() => child = Some(self.spawn().map_err(&failed)?),
                    None => {}
                }
            }
            sleep(Duration::from_millis(50)).await;
        }
    }
    /// It outlives this process and its terminal, and has nothing of them.
    #[cfg(unix)]
    fn spawn(&self) -> std::result::Result<Child, String> {
        use std::process::Stdio;
        // Linux tells the path of a program that was replaced since with
        // ` (deleted)` at its end.
        if !self.program.is_file() {
            return Err("cannot be started: hamn was replaced while it ran; repeat the command".into());
        }
        let home = crate::platform::config_home(false, |name| std::env::var_os(name)).unwrap_or_default();
        let mut command = tokio::process::Command::new(&self.program);
        command.arg("service-host").current_dir(&self.store.root).env_clear().env("HOME", home);
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        // SAFETY: setsid may be called between fork and exec, and nothing else is.
        unsafe {
            command.pre_exec(|| if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
        command.spawn().map_err(|error| format!("cannot be started: {error}"))
    }
    #[cfg(windows)]
    fn spawn(&self) -> std::result::Result<Child, String> {
        use std::process::Stdio;
        use windows_sys::Win32::{
            Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation},
            System::{
                Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE},
                Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW},
            },
        };
        for which in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // A child gets every handle that can be inherited, such as the pipe of
            // a script that waits for its end.
            // SAFETY: an invalid handle is refused, and leaves nothing changed.
            unsafe { SetHandleInformation(GetStdHandle(which), HANDLE_FLAG_INHERIT, 0) };
        }
        let folder = wsl::plain(&self.store.root).ok_or("cannot be started: the path of the home is no Unicode")?;
        let start = |flags| {
            let mut command = tokio::process::Command::new(&self.program);
            command.arg("service-host").current_dir(&folder);
            command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            // Not DETACHED_PROCESS: each wsl.exe that it starts would open a window.
            command.creation_flags(flags | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP).spawn()
        };
        let started = start(CREATE_BREAKAWAY_FROM_JOB).or_else(|error| {
            if !is_denied(&error) {
                return Err(error);
            }
            let started = start(0)?;
            self.is_tied.store(true, Ordering::Relaxed);
            Ok(started)
        });
        started.map_err(|error| format!("cannot be started: {error}"))
    }
}

/// `hamn service-host`, with `--login` from the login of the user: exit code 0
/// when nothing is open or it was told to stop, 3 when another one runs for
/// this home.
pub fn service_host(login: bool) -> i32 {
    #[cfg(unix)]
    alone();
    modes::finish(async {
        #[cfg(windows)]
        if login {
            return after_login(&Arc::new(Store::open()?)).await;
        }
        let host = Host::new(Arc::new(Store::open()?), Engines::default(), driver::LIMITS);
        Ok(if host.serve(login, modes::told_to_stop()?).await? { 0 } else { 3 })
    })
}
/// The program of a Run key gets a window that stays for as long as it runs, so
/// it leaves the work to a process without one.
#[cfg(windows)]
async fn after_login(store: &Arc<Store>) -> Result<i32> {
    if !starts_for_login(store).await? {
        return Ok(3);
    }
    Client::new(store.clone()).spawn().map_err(|why| Failure::new("operationFailed", format!("service-host {why}")))?;
    Ok(0)
}
/// Leaves in the open list what a login opens; `false` when a process runs
/// already, whose services they are.
async fn starts_for_login(store: &Store) -> Result<bool> {
    let mut is_free = Ok(false);
    change_list(store, |open| {
        // Under the lock of the list: a process that began before it was given
        // has what the list says. Where the session is known, `change_list` has
        // left what a login opens, and what is there besides was opened since.
        is_free = store.try_lock(LockName::Host).map(|held| held.is_some());
        if matches!(is_free, Ok(true)) && clock::session().is_none() {
            open.retain(|name, _| opens_at_login(store, name));
        }
    })
    .await?;
    is_free
}
/// Before anything of this process is open: closes what the command had that
/// started it, such as the pipe of a script that waits for its end. All services
/// share the descriptors that systemd would give each.
#[cfg(unix)]
fn alone() {
    let open: Vec<i32> = std::fs::read_dir("/dev/fd")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    for descriptor in open.into_iter().filter(|descriptor| *descriptor > 2) {
        // SAFETY: nothing of this process uses it yet. That of the list itself is
        // closed already, which is an error that changes nothing.
        unsafe { libc::close(descriptor) };
    }
    let mut limit = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: `limit` is valid for both calls. A failure leaves the limit.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
            limit.rlim_cur = limit.rlim_max;
            libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
        }
    }
}

#[cfg(test)]
#[path = "resident_tests.rs"]
mod tests;
#[cfg(all(test, target_os = "linux"))]
#[path = "resident_live.rs"]
mod live;
