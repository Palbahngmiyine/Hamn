//! Connections between services (design 5.6, 17.4): who may open one, and how
//! the caller reaches the target. The lines are those of macOS:
//! `{"from":"web"}`, `{"ok":true}`, `{"ok":false,"reason":"busy"}`.
use super::{
    conn::{Conn, Stream},
    mux::Refusal,
    store::Store,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;

/// By name: the queue of the listener of each open service.
pub type Queues = HashMap<String, mpsc::Sender<Box<dyn Stream>>>;

/// How a target is reached. A target that sleeps wakes by it.
#[derive(Clone)]
pub enum Mesh {
    /// `mesh.sock` of the target's directory, which systemd holds.
    Sockets(Arc<Store>),
    /// The resident process: a channel to the listener of each open service.
    Channels(Arc<Mutex<Queues>>),
}
impl Mesh {
    /// Until the target answers: at most 20 min of awake time, since it may
    /// wait for a target of its own. `Stopped`: nobody listens. A full queue is
    /// tried again for 5 s, then `Busy`. Dropping it frees the target.
    pub async fn dial(&self, _from: &str, _target: &str) -> Result<Conn, Refusal> {
        todo!()
    }
}
/// An accepted connection of another service, before it is answered.
pub struct Asked {
    pub from: String,
    stream: Box<dyn Stream>,
}
/// Reads the line within 5 s and looks whether the definition of `from` names
/// `me` in `connects`. `None`: it went away or was refused and answered.
pub async fn asked(_store: &Store, _me: &str, _stream: Box<dyn Stream>) -> Option<Asked> {
    todo!()
}
impl Asked {
    pub async fn accept(self) -> std::io::Result<Conn> {
        todo!()
    }
    pub async fn refuse(self, _why: Refusal) {
        todo!()
    }
}
