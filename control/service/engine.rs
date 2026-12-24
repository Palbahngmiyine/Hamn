//! One Docker Engine: how to reach it, how long to wait for it, and what an
//! answer means. The only file that names bollard's client.
//!
//! - Requests use API version 1.44 (Docker 25) and nothing newer is needed.
//! - Every answer except the streams of `attach` and `wait` has at most
//!   `ANSWER_MAX` bytes and 30 s from the first byte sent to the last read,
//!   `stop` its grace and 20 s more, `load` and `archive` 120 s.
//! - Dropping a call closes its connection. The engine may still carry it out:
//!   whoever drops a change has to look by name afterwards.
use super::{
    policy::{
        engine::{Info, Version},
        resources::{Limits, Reported},
    },
    store::Place,
};
use bollard::{
    Docker,
    models::{ContainerCreateBody, NetworkCreateRequest},
};
use std::{
    collections::{BTreeMap, HashMap},
    net::Ipv4Addr,
    pin::Pin,
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncWrite};

/// Why a call has no answer to use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// No connection was made: nothing reached the engine.
    Unreached(String),
    /// 404.
    Missing(String),
    /// Another refusal; nothing was changed.
    Refused { status: u16, message: String },
    /// The connection ended or the time passed after the request went out. A
    /// change may have happened or may still happen.
    Unknown(String),
    /// An answer outside the API, or a name that holds something of another.
    Broken(String),
}
impl Fault {
    /// `dockerUnreachable`, `notFound`, `operationFailed`, `outcomeUnknown`,
    /// `invalidResponse`; the message names the call and the engine.
    pub fn failure(self, _doing: &str) -> crate::model::Failure {
        todo!()
    }
}
pub type Answer<T> = Result<T, Fault>;

/// Where a request goes. `Tcp` only for the fake engine.
#[derive(Clone, Debug)]
pub enum Reach {
    Place(Place),
    #[cfg(test)]
    Tcp(std::net::SocketAddr),
}

/// From a recorded place to its engine. The fake engine replaces every place
/// here, below the check of the address, and nowhere else.
#[derive(Clone, Default)]
pub struct Engines {
    #[cfg(test)]
    pub instead: Option<std::net::SocketAddr>,
}
impl Engines {
    /// Connects to nothing. Whether it is the recorded one is `wake::reach`'s.
    pub fn engine(&self, _place: &Place) -> crate::model::Result<Engine> {
        todo!()
    }
    /// Whether nothing can run there, because the distribution is off or gone.
    /// `wsl.exe --list --running` tells it without starting one. Every other
    /// place: false at once.
    pub async fn is_off(&self, _place: &Place) -> crate::model::Result<bool> {
        todo!()
    }
}

#[derive(Clone)]
pub struct Engine {
    docker: Docker,
    reach: Reach,
}

pub struct Described {
    pub id: String,
    pub info: Info,
    pub version: Version,
    pub total_memory_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    /// `running`, `paused` and `restarting` of the engine.
    pub running: bool,
    pub exit_code: i64,
    pub out_of_memory: bool,
    pub error: String,
    pub limits: Reported,
    pub restarts: bool,
    pub image_id: String,
    pub user: String,
    pub network_mode: String,
    /// By name; the ID is empty until the first start.
    pub networks: BTreeMap<String, (String, Vec<Ipv4Addr>)>,
    pub extra_hosts: Vec<String>,
    pub volumes: Vec<(String, String)>,
}
pub struct Network {
    pub id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub ipv6: bool,
    pub subnets: Vec<String>,
}

/// The streams of one container. `output` gives the payloads of standard
/// output and standard error; a piece that ends in the middle is an error.
/// Dropping both closes the attachment. `input.shutdown()` ends the
/// container's standard input.
pub struct Attached {
    pub output: Pin<Box<dyn AsyncRead + Send>>,
    pub errors: tokio::sync::watch::Receiver<String>,
    pub input: Pin<Box<dyn AsyncWrite + Send>>,
}

impl Engine {
    /// Connects to nothing yet.
    pub fn new(_reach: Reach) -> crate::model::Result<Self> {
        todo!()
    }
    pub fn docker(&self) -> &Docker {
        &self.docker
    }
    pub async fn describe(&self) -> Answer<Described> {
        todo!()
    }
    /// By name or ID. `Ok(None)`: none.
    pub async fn container(&self, _name: &str) -> Answer<Option<Container>> {
        todo!()
    }
    /// All with this label, those that never started too (`all=true`).
    pub async fn containers(&self, _label: &str) -> Answer<Vec<Container>> {
        todo!()
    }
    /// Its ID and the engine's warnings.
    pub async fn create(&self, _name: &str, _body: ContainerCreateBody) -> Answer<(String, Vec<String>)> {
        todo!()
    }
    /// Returns after `101`; only then may the container be started or a byte be
    /// written.
    pub async fn attach(&self, _id: &str, _stdin: bool) -> Answer<Attached> {
        todo!()
    }
    /// Success also when it runs already.
    pub async fn start(&self, _id: &str) -> Answer<()> {
        todo!()
    }
    /// SIGTERM, SIGKILL after `grace`. Success also when it is absent or off.
    pub async fn stop(&self, _name: &str, _grace: Duration) -> Answer<()> {
        todo!()
    }
    /// Kills and removes with its anonymous volumes. Absent is success.
    pub async fn remove(&self, _name: &str) -> Answer<()> {
        todo!()
    }
    /// Until it does not run (`condition=not-running`); no time limit.
    pub async fn wait(&self, _id: &str) -> Answer<()> {
        todo!()
    }
    pub async fn update(&self, _id: &str, _limits: &Limits) -> Answer<()> {
        todo!()
    }
    /// Memory in use without the page cache.
    pub async fn used_bytes(&self, _id: &str) -> Answer<Option<u64>> {
        todo!()
    }
    pub async fn connect(&self, _network: &str, _container: &str, _link_local: &[Ipv4Addr]) -> Answer<()> {
        todo!()
    }
    pub async fn network(&self, _name_or_id: &str) -> Answer<Option<Network>> {
        todo!()
    }
    pub async fn networks(&self, _label: Option<&str>) -> Answer<Vec<Network>> {
        todo!()
    }
    pub async fn create_network(&self, _body: NetworkCreateRequest) -> Answer<String> {
        todo!()
    }
    pub async fn remove_network(&self, _id: &str) -> Answer<()> {
        todo!()
    }
    /// The labels of the volume. `Ok(None)`: none.
    pub async fn volume(&self, _name: &str) -> Answer<Option<HashMap<String, String>>> {
        todo!()
    }
    pub async fn create_volume(
        &self,
        _name: &str,
        _labels: HashMap<String, String>,
    ) -> Answer<HashMap<String, String>> {
        todo!()
    }
    pub async fn remove_volume(&self, _name: &str) -> Answer<()> {
        todo!()
    }
    /// ID, architecture and declared `VOLUME`s.
    pub async fn image(&self, _name: &str) -> Answer<Option<Image>> {
        todo!()
    }
    pub async fn tag(&self, _image_id: &str, _tag: &str) -> Answer<()> {
        todo!()
    }
    /// Removes only the tag, never an image by ID.
    pub async fn untag(&self, _tag: &str) -> Answer<()> {
        todo!()
    }
    pub async fn link_target(&self, _container: &str, _path: &str) -> Answer<Option<String>> {
        todo!()
    }
    /// At most `cap` bytes of the tar of `path`; more is cut, not refused.
    pub async fn archive(&self, _container: &str, _path: &str, _cap: usize) -> Answer<Vec<u8>> {
        todo!()
    }
    pub async fn put_archive(&self, _container: &str, _parent: &str, _tar: Vec<u8>) -> Answer<()> {
        todo!()
    }
}
pub struct Image {
    pub id: String,
    pub architecture: String,
    pub volumes: Vec<String>,
    pub user: String,
}
