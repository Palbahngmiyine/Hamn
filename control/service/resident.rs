//! `hamn service-host`: one process for a home that keeps the addresses of all
//! open services and runs each as a task (design 17.6). The open list on disk
//! is the truth; the channel only says that it changed.
use super::{
    driver::{self, Status},
    engine::Engines,
    mesh::Mesh,
    objects::{GRACE, Probes},
    policy::{Listen, Listening},
    store::{LockName, Store},
    wake::{self, Context},
};
use crate::model::{Failure, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// One line of JSON, at most 4 KiB, answered by one line of at most 64 KiB:
/// `{"ok":true,"data":…}` or `{"ok":false,"error":{code,message}}`. The socket
/// is private to the user (0600, SO_PEERCRED; pipe: owner only). `service-run`
/// answers `status` on `<dir>/run.sock` in the same way.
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
/// The process itself. Also used in a test, without the process.
pub struct Host {
    store: Arc<Store>,
    engines: Engines,
    mesh: Mesh,
    open: Mutex<HashMap<String, Open>>,
    limits: super::policy::MachineLimits,
}
struct Open {
    stop: CancellationToken,
    poke: tokio::sync::mpsc::Sender<Poke>,
    status: watch::Receiver<Status>,
    listen: Option<Listen>,
    task: tokio::task::JoinHandle<()>,
}
impl Host {
    pub fn new(store: Arc<Store>, engines: Engines, limits: super::policy::MachineLimits) -> Arc<Self> {
        let mesh = Mesh::Channels(store.clone(), Arc::default());
        Arc::new(Self { store, engines, mesh, open: Mutex::default(), limits })
    }
    pub async fn command(self: &Arc<Self>, command: Command) -> Result<Value> {
        match command {
            Command::Status { service } => {
                let status = self.open.lock().unwrap().get(&service).map(|open| open.status.borrow().clone());
                let status = status.ok_or_else(|| Failure::new("notFound", "its address is not open"))?;
                Ok(serde_json::to_value(driver::report(&status).await).expect("a report is JSON"))
            }
            Command::Sync { service } => self.sync(service).await.map(|()| Value::Null),
            Command::Halt { service } => {
                self.halt(&service).await;
                Ok(Value::Null)
            }
            Command::Wake { service } => {
                let pokes = self.open.lock().unwrap().get(&service).map(|open| open.poke.clone());
                let sent = match pokes {
                    Some(pokes) => pokes.send(Poke::Wake).await.is_ok(),
                    None => false,
                };
                if !sent {
                    return Err(Failure::new("operationFailed", "its address is not open"));
                }
                Ok(Value::Null)
            }
        }
    }
    async fn halt(&self, name: &str) {
        let open = self.open.lock().unwrap().remove(name);
        if let Mesh::Channels(_, queues) = &self.mesh {
            queues.lock().unwrap().remove(name);
        }
        if let Some(open) = open {
            open.stop.cancel();
            let _ = open.task.await;
        }
    }
    async fn sync(self: &Arc<Self>, name: String) -> Result<()> {
        let Some(entry) = self.store.open_list()?.open.remove(&name) else {
            self.halt(&name).await;
            return Ok(());
        };
        let spec = self.store.service(&name)?.spec()?.ok_or_else(|| super::switch::missing(&name))?;
        let poke = {
            let open = self.open.lock().unwrap();
            open.get(&name).filter(|open| open.listen == spec.listen).map(|open| open.poke.clone())
        };
        if let Some(poke) = poke {
            if entry.do_not_wake {
                let _ = poke.send(Poke::Rest).await;
            }
            return Ok(());
        }
        self.halt(&name).await;
        let (queue, calls) = tokio::sync::mpsc::channel(64);
        let listener = super::listener::Listener::bind(spec.listen, calls)
            .map_err(|error| Failure::new("operationFailed", format!("cannot open the address of {name}: {error}")))?;
        if let Mesh::Channels(_, queues) = &self.mesh {
            queues.lock().unwrap().insert(name.clone(), queue);
        }
        let (poke, pokes) = tokio::sync::mpsc::channel(1);
        let (sender, status) = watch::channel(Status::default());
        let stop = CancellationToken::new();
        let life =
            keep(self.clone(), name.clone(), listener, pokes, sender, stop.clone(), spec.idle_ms == 0, false);
        let open = Open { stop, poke, status, listen: spec.listen, task: tokio::spawn(life) };
        self.open.lock().unwrap().insert(name, open);
        Ok(())
    }
    /// Opens every entry of the open list that counts after this boot; `login`:
    /// only those with atLogin. Answers commands at once. Ends when none is
    /// open.
    pub async fn serve(self: Arc<Self>, _login: bool, _stop: CancellationToken) -> Result<()> {
        todo!()
    }
}
/// The life of one open service: a run for each connection, wake or, without
/// idleSeconds, at once. `left`: an earlier process had it open, so what may
/// still run is stopped first; connections wait meanwhile. Nothing else of
/// this process starts or cleans this service.
#[allow(clippy::too_many_arguments)]
async fn keep(
    host: Arc<Host>,
    name: String,
    mut listener: super::listener::Listener,
    mut pokes: tokio::sync::mpsc::Receiver<Poke>,
    status: watch::Sender<Status>,
    stop: CancellationToken,
    never_sleeps: bool,
    left: bool,
) {
    let context = Context { store: host.store.clone(), engines: host.engines.clone(), mesh: host.mesh.clone(), name, making: Default::default() };
    if left {
        tokio::select! { _ = stop.cancelled() => return, cleaned = wake::clean(&context, GRACE, Duration::from_secs(40), Probes::Leave) => if let Err(failure) = cleaned { eprintln!("hamn: {}", failure.message); } }
    }
    let mut again = never_sleeps && !rests(&host.store, &context.name);
    while !stop.is_cancelled() {
        if !again {
            tokio::select! { _ = stop.cancelled() => return, _ = listener.next(Listening::Watch) => {}, Some(poke) = pokes.recv() => if matches!(poke, Poke::Rest) { continue } }
        }
        wakes(&host.store, &context.name);
        again = never_sleeps;
        let run = stop.child_token();
        let ended = driver::run(context.clone(), &mut listener, &host.limits, &status, &run);
        tokio::pin!(ended);
        loop {
            tokio::select! { _ = &mut ended => break, Some(poke) = pokes.recv() => { again = matches!(poke, Poke::Wake); run.cancel() } }
        }
    }
}
/// `do_not_wake` of the open list.
fn rests(store: &Store, name: &str) -> bool {
    store.open_list().is_ok_and(|list| list.open.get(name).is_some_and(|entry| entry.do_not_wake))
}
/// Clears it, when it is set: a connection or a `vm start` came.
fn wakes(store: &Store, name: &str) {
    let clear = || {
        if !rests(store, name) {
            return Ok(());
        }
        let held = store
            .try_lock(LockName::OpenList)?
            .ok_or_else(|| Failure::new("conflict", "the list of open services is in use"))?;
        let mut list = store.open_list()?;
        if let Some(entry) = list.open.get_mut(name) {
            entry.do_not_wake = false;
        }
        store.set_open_list(&list, &held)
    };
    if let Err(failure) = clear() {
        eprintln!("hamn: {}", failure.message);
    }
}
/// The commands' side of the channel.
#[derive(Clone)]
pub struct Client {
    store: Arc<Store>,
}
impl Client {
    pub fn new(store: Arc<Store>) -> Self {
        Self { store }
    }
    /// Whether the process answers. `start`: starts it when none does, detached,
    /// no inherited handle, its lock file held for its life; 5 s to answer.
    pub async fn reach(&self, start: bool) -> Result<bool> {
        if !start {
            return Ok(false);
        }
        Err(Failure::new("unsupportedOnPlatform", "a computer without a systemd user manager is not in this build"))
    }
    pub async fn ask(&self, _command: Command) -> Result<Value> {
        todo!()
    }
}
/// `hamn service-host`, with `--login` from the login of the user: exit code 0
/// when nothing is open or it was told to stop, 3 when another one runs for
/// this home.
pub fn service_host(_login: bool) -> i32 {
    super::modes::not_yet("service-host")
}
