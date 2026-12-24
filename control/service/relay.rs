//! Everything that flows for one run of a service: its two helpers, the
//! connections of clients, and those that the service opens to `connects`.
//! One task owns both `Mux`es; each connection has a task of its own. The task
//! that reads a helper never waits for a client or for the caller.
//!
//! At most 200 connections, both directions together, those that wait for an
//! answer too; 64 to one target.
use super::{engine::Attached, listener::Incoming, mesh::Mesh, spec::Protocol};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The inner helper reached the port.
    Ready,
    /// One of `forward` is over.
    Closed,
    TargetWaitBegin,
    TargetWaitEnd,
    /// A helper ended or broke the protocol, with a sentence. Once.
    Broken(String),
}
pub struct Settings {
    pub name: String,
    pub targets: Vec<String>,
    pub protocol: Protocol,
    pub mesh: Mesh,
}

/// Whoever makes it ends it with `finish` or `cancel`: a drop resets every
/// connection too, but reports nothing, and the machine would wait for the
/// reports.
pub struct Relay {
    commands: mpsc::UnboundedSender<Command>,
}
enum Command {
    Outer(Attached, oneshot::Sender<Result<(), String>>),
    Inner(Attached),
    Forward(Incoming),
    Ports(oneshot::Sender<Vec<u16>>),
    Finish(Duration, oneshot::Sender<()>),
    Cancel(oneshot::Sender<()>),
    Status(oneshot::Sender<Counts>),
}
/// With the names that macOS has in `vm status`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub open: usize,
    pub from: Vec<(String, usize)>,
    pub targets: Vec<Target>,
    pub last_activity_ms: i64,
}
/// `open`: answered ones. `total` and `failed` since the start of this run.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub name: String,
    pub open: usize,
    pub waiting: usize,
    pub total: u64,
    pub failed: u64,
    pub last_activity_ms: Option<i64>,
    pub last_failure: Option<String>,
}

impl Relay {
    /// `report` returns at once; the relay never waits for the driver.
    pub fn new(_settings: Settings, _report: impl Fn(Event) + Send + 'static) -> Self {
        todo!()
    }
    /// Before the helper is started. The answer comes with its READY.
    pub fn outer(&self, _attached: Attached) -> oneshot::Receiver<Result<(), String>> {
        todo!()
    }
    pub fn inner(&self, _attached: Attached) {
        todo!()
    }
    /// Takes over an accepted connection. Reports `Closed` once, also when the
    /// limit or the service refuses it.
    pub fn forward(&self, _incoming: Incoming) {
        todo!()
    }
    /// Stops the attempts of the inner helper; within 2 s, else empty.
    pub async fn ports(&self) -> Vec<u16> {
        todo!()
    }
    /// The service has ended: delivers what clients still have to read for at
    /// most `limit`, then resets the rest and ends the helpers' input. Safe to
    /// drop, also without either helper; a `cancel` may follow.
    pub async fn finish(&self, _limit: Duration) {
        todo!()
    }
    /// Now, with resets, waiting for nobody. As `finish`, it reports the end of
    /// every connection and of every wait for a target before it returns, and
    /// nothing afterwards. Repeatable.
    pub async fn cancel(&self) {
        todo!()
    }
    pub async fn counts(&self) -> Counts {
        todo!()
    }
}
