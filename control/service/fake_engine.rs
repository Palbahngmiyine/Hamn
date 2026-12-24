//! A Docker Engine for tests: HTTP on 127.0.0.1, with the state and the odd
//! rules of a real one, and failures at a chosen request.
use super::engine::Engines;
use std::{collections::BTreeMap, time::Duration};

/// `Before`: the change is not made. `After`: it is made.
#[derive(Clone, Copy, Debug)]
pub enum When {
    Before,
    After,
}
#[derive(Clone, Debug)]
pub enum How {
    Status(u16, &'static str),
    Drop,
    /// Until `release` or the client goes.
    Hold,
    Answer(Vec<u8>),
}
/// What the container of image `app` does.
#[derive(Clone, Debug)]
pub struct App {
    pub ready_after: Option<Duration>,
    pub exits_after: Option<(Duration, i64)>,
    pub obeys_term: bool,
    pub prints: Vec<u8>,
    pub connects: Vec<(String, Vec<u8>)>,
    pub used_bytes: u64,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Name to (runs, writes into the root disk that are there).
    pub containers: BTreeMap<String, (bool, Vec<String>)>,
    pub networks: BTreeMap<String, String>,
    pub volumes: BTreeMap<String, Vec<String>>,
    pub tags: Vec<String>,
}
pub struct FakeEngine {
    _private: (),
}
impl FakeEngine {
    pub async fn start() -> Self {
        todo!()
    }
    pub fn engines(&self) -> Engines {
        todo!()
    }
    pub fn app(&self, _app: App) {
        todo!()
    }
    /// The nth request from now on, from 1, whose `METHOD /path` starts so.
    pub fn fail(&self, _request: &str, _nth: usize, _when: When, _how: How) {
        todo!()
    }
    pub fn release(&self) {
        todo!()
    }
    /// Answers nothing; containers go on. `kill`: they end, as with live-restore off.
    pub fn off(&self, _kill: bool) {
        todo!()
    }
    pub fn on(&self) {
        todo!()
    }
    pub fn requests(&self) -> Vec<String> {
        todo!()
    }
    pub fn snapshot(&self) -> Snapshot {
        todo!()
    }
}
