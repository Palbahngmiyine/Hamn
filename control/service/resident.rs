//! `hamn service-host`: one process for a home that keeps the addresses of all
//! open services and runs each as a task (design 17.6). The open list on disk
//! is the truth; the channel only says that it changed.
use super::{
    driver::{self, Status},
    engine::Engines,
    mesh::Mesh,
    objects::{GRACE, Probes},
    policy::Listening,
    store::Store,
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
    task: tokio::task::JoinHandle<()>,
}
impl Host {
    pub fn new(_store: Arc<Store>, _engines: Engines, _limits: super::policy::MachineLimits) -> Arc<Self> {
        todo!()
    }
    pub async fn command(self: &Arc<Self>, _command: Command) -> Result<Value> {
        todo!()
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
    let context = Context { store: host.store.clone(), engines: host.engines.clone(), mesh: host.mesh.clone(), name };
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
fn rests(_store: &Store, _name: &str) -> bool {
    todo!()
}
/// Clears it, when it is set: a connection or a `vm start` came.
fn wakes(_store: &Store, _name: &str) {
    todo!()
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
