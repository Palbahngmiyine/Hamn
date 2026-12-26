//! A Docker Engine for tests: HTTP on 127.0.0.1, with the state and the odd
//! rules of a real one, and failures at a chosen request.
//!
//! - `rules.rs` asks it and a real engine the same questions. Not asked there:
//!   an engine that goes off and comes back (seen by hand with dockerd 29.1.3),
//!   one without `MemoryLimit`, the removal of an image that is in use, and a
//!   pull, since a test downloads nothing.
//! - A request that it does not know is 501, never a guess.
//! - A change goes on when its client leaves, as in the real one, and ends when
//!   the engine goes off.
//! - Whatever a user can do through the API, such as removing a network behind
//!   our back, a test does through the API too.
//! - Times are those of tokio. Everything ends with the `FakeEngine`.
use super::engine::Engines;
use base64::{Engine as _, prelude::BASE64_STANDARD};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    future::{Future, poll_fn},
    io::ErrorKind::AddrInUse,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, MutexGuard},
    task::Poll,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpSocket, TcpStream},
    sync::{mpsc, oneshot, watch},
};
use tokio_util::sync::CancellationToken;

mod helper;
mod http;
mod rules;
mod tests;

/// `Before`: the change is not made. `After`: it is made. `attach` changes
/// nothing, so there both are the same.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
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
    /// So long, and then it goes on, also when the client has gone.
    Slow(Duration),
    /// 200 with this body.
    Answer(Vec<u8>),
}

/// What a service container does. It sends every connection back what it gets,
/// and each start leaves a line in its root disk and in its volumes.
#[derive(Clone, Debug)]
pub struct App {
    /// `None`: it listens on [`OTHER_PORT`] instead of its own.
    pub ready_after: Option<Duration>,
    /// Counted from the last byte of `prints`. With 137 the kernel ended it for
    /// its memory.
    pub exits_after: Option<(Duration, i64)>,
    /// Ends with 0 at a SIGTERM.
    pub obeys_term: bool,
    /// On standard output at each start. Unread, some MiB keep it from ending.
    pub prints: Vec<u8>,
    /// Target and what it is sent, once at each start, through the outer helper.
    /// The root disk then has `db said ...`, `db refused 2`, `db reset`, or `db
    /// failed` when no address answers.
    pub connects: Vec<(String, Vec<u8>)>,
    pub used_bytes: u64,
}
impl Default for App {
    fn default() -> Self {
        Self {
            ready_after: Some(Duration::ZERO),
            exits_after: None,
            obeys_term: true,
            prints: Vec::new(),
            connects: Vec::new(),
            used_bytes: 32 << 20,
        }
    }
}
/// Where an app listens that is never ready.
pub const OTHER_PORT: u16 = 9999;

/// The owner of a folder, or where a link leads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Folder(u64, u64),
    Link(String),
    File(String),
}
/// What an image holds, besides what its container does.
#[derive(Clone, Debug)]
pub struct Image {
    pub app: App,
    pub architecture: &'static str,
    pub user: String,
    pub has_command: bool,
    pub volumes: Vec<String>,
    pub labels: BTreeMap<String, String>,
    /// Absolute paths; folders above them are root's.
    pub files: Vec<(String, Node)>,
    /// It has the layer and the comment of a `docker import` of no bytes.
    pub is_import_of_nothing: bool,
}
impl Default for Image {
    fn default() -> Self {
        Self {
            app: App::default(),
            architecture: "arm64",
            user: String::new(),
            has_command: true,
            volumes: Vec::new(),
            labels: BTreeMap::new(),
            files: Vec::new(),
            is_import_of_nothing: false,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// Name to (runs, writes into the root disk that are there).
    pub containers: BTreeMap<String, (bool, Vec<String>)>,
    /// Name to ID, without the three that every engine has.
    pub networks: BTreeMap<String, String>,
    /// Name to the writes.
    pub volumes: BTreeMap<String, Vec<String>>,
    pub tags: Vec<String>,
}

/// It runs from `start` until it is dropped.
pub struct FakeEngine {
    core: Arc<Core>,
}
impl Drop for FakeEngine {
    fn drop(&mut self) {
        self.core.alive.cancel();
        let mut state = self.core.state();
        state.epoch.cancel();
        state.door = None;
    }
}
impl FakeEngine {
    /// With the image `app` and no container.
    pub async fn start() -> Self {
        let listener = listening(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let address = listener.local_addr().unwrap();
        let (one, other) = tokio::join!(TcpStream::connect(address), listener.accept());
        let port = (one.unwrap(), other.unwrap().0);
        let core = Arc::new(Core {
            address,
            _port: port,
            alive: CancellationToken::new(),
            changed: watch::Sender::new(()),
            released: watch::Sender::new(()),
            state: Mutex::new(State::new(address.port())),
        });
        let engine = Self { core };
        engine.image("app", Image::default());
        engine.open(listener);
        engine
    }
    pub fn address(&self) -> SocketAddr {
        self.core.address
    }
    pub fn engines(&self) -> Engines {
        Engines { instead: Some(self.core.address), ..Engines::default() }
    }
    /// What the containers of image `app` do from their next start on.
    pub fn app(&self, app: App) {
        let mut state = self.core.state();
        state.images.iter_mut().find(|image| image.names.iter().any(|name| name == "app:latest")).unwrap().image.app =
            app;
    }
    /// Another image, or other contents for one that is there. Its ID.
    pub fn image(&self, name: &str, image: Image) -> String {
        let (mut state, name) = (self.core.state(), with_tag(name));
        let id = format!("sha256:{}", digest(&name));
        state.images.retain(|there| there.id != id);
        state.images.push(Stored { id: id.clone(), names: vec![name], image, helper: false });
        id
    }
    /// An image that the engine does not have and a pull gets.
    #[cfg(unix)]
    pub fn registry(&self, name: &str, image: Image) {
        self.core.state().registry.push((with_tag(name), image));
    }
    /// The ID that the image `made` of the registry gets.
    #[cfg(unix)]
    pub fn made(&self) -> String {
        format!("sha256:{}", digest(&with_tag("made")))
    }
    /// The same engine for another home. It ends with the first of the two.
    pub fn same(&self) -> Self {
        Self { core: self.core.clone() }
    }
    /// An image with the connection helper, as after a load. Its ID.
    pub fn helper(&self) -> String {
        let id = self.image("hamn-helper-of-a-test", Image { user: "65532:65532".into(), ..Default::default() });
        self.core.state().images.last_mut().unwrap().helper = true;
        id
    }
    /// What a role of the helper that answers once says instead of its own
    /// answer, and its status; `None`: it stays until it is stopped.
    pub fn says(&self, role: &str, text: &str, status: Option<i64>) {
        self.core.state().says.insert(role.into(), (text.into(), status));
    }
    /// Whether containers of different networks are kept from each other.
    pub fn apart(&self, are: bool) {
        self.core.state().apart = are;
    }
    /// As with `"bridge": "none"`: the engine has no default bridge.
    pub fn no_bridge(&self) {
        self.core.state().networks.retain(|network| network.name != "bridge");
    }
    /// As a rootless one: its computer is in the network 10.0.2.0/24, whose
    /// gateway is the loopback of the real computer when `reached`.
    pub fn rootless(&self, reached: bool) {
        self.rootless_in(Ipv4Addr::new(10, 0, 2, 0), reached);
    }
    /// The same in another network of 256 addresses, as with `--cidr` of
    /// RootlessKit.
    pub fn rootless_in(&self, network: Ipv4Addr, reached: bool) {
        self.core.state().rootless = Some((network, reached));
    }
    /// A member of `/info`. `NCPU` and `MemoryLimit` also change what the engine
    /// takes.
    pub fn info(&self, member: &str, value: Value) {
        self.core.state().info[member] = value;
    }
    /// Like an engine with `userns-remap` whose first user and group are `first`.
    /// Before anything is made in it.
    pub fn remap(&self, first: u64) {
        self.info("SecurityOptions", json!(["name=seccomp,profile=builtin", "name=userns", "name=cgroupns"]));
        self.info("DockerRootDir", json!(format!("/var/lib/docker/{first}.{first}")));
        self.core.state().first_id = first;
    }
    /// As an engine of another version might: `Engine` knows no empty image of Hamn
    /// that is made from now on.
    pub fn shows_empty_images_otherwise(&self) {
        self.core.state().hides_empty_images = true;
    }
    /// A member of `/version`.
    pub fn version(&self, member: &str, value: Value) {
        self.core.state().version[member] = value;
    }
    /// The nth request from now on, from 1, whose text in [`Self::requests`]
    /// starts with `request`; every one starts with "".
    pub fn fail(&self, request: &str, nth: usize, when: When, how: How) {
        assert!(nth > 0, "requests count from 1");
        self.core.state().faults.push(Fault { request: request.into(), left: nth, when, how });
    }
    /// What was to fail and has not yet does not.
    pub fn mend(&self) {
        self.core.state().faults.clear();
    }
    /// Lets all go on that are held now.
    pub fn release(&self) {
        self.core.released.send_replace(());
    }
    /// Refuses every connection and cuts those that are there; containers go
    /// on, helpers too, since only dockerd would end their input. `kill`: they
    /// end, as with live-restore off when dockerd comes back.
    pub fn off(&self, kill: bool) {
        let mut state = self.core.state();
        state.epoch.cancel();
        state.door = None;
        state.requests.push(if kill { "off, killing".into() } else { "off".into() });
        for container in state.containers.iter_mut() {
            container.removing = false;
            if kill {
                container.kill.cancel();
            }
        }
    }
    /// Answers at the same address. The default bridge is another one then.
    pub fn on(&self) {
        // A program that another test starts has a copy of the listener that
        // `off` closed, until it is executed.
        let begun = std::time::Instant::now();
        let listener = loop {
            match listening(self.core.address) {
                Err(error) if error.kind() == AddrInUse && begun.elapsed() < Duration::from_secs(5) => {
                    std::thread::sleep(Duration::from_millis(1))
                }
                listener => break listener.unwrap(),
            }
        };
        self.open(listener);
    }
    fn open(&self, listener: TcpListener) {
        let mut state = self.core.state();
        assert!(state.door.is_none(), "the engine is on");
        state.door = Some(listener);
        state.epoch = CancellationToken::new();
        let id = state.id("network");
        if let Some(bridge) = state.networks.iter_mut().find(|network| network.name == "bridge") {
            bridge.id = id;
        }
        let (core, epoch) = (self.core.clone(), state.epoch.clone());
        tokio::spawn(async move {
            let accept = async {
                while let Some(stream) = poll_fn(|context| match &core.state().door {
                    Some(listener) => listener.poll_accept(context).map(|stream| stream.ok()),
                    None => Poll::Ready(None),
                })
                .await
                {
                    let (core, epoch) = (core.clone(), epoch.clone());
                    // `run_until_cancelled` would still give an answer that is
                    // there at the same time.
                    tokio::spawn(async move {
                        tokio::select! { biased; _ = epoch.cancelled() => {}, _ = core.serve(stream.0) => {} }
                    });
                }
            };
            epoch.run_until_cancelled(accept).await
        });
    }
    /// `METHOD /path?query` of each since `start`, without the version before the
    /// path and with the query as it was sent.
    pub fn requests(&self) -> Vec<String> {
        self.core.state().requests.clone()
    }
    /// What each `POST /containers/create` asked for.
    pub fn create_bodies(&self) -> Vec<Value> {
        self.core.state().create_bodies.clone()
    }
    pub fn snapshot(&self) -> Snapshot {
        let state = self.core.state();
        Snapshot {
            containers: state
                .containers
                .iter()
                .map(|one| (one.name.clone(), (one.running, one.writes.clone())))
                .collect(),
            networks: state
                .networks
                .iter()
                .filter(|one| !one.built_in)
                .map(|one| (one.name.clone(), one.id.clone()))
                .collect(),
            volumes: state.volumes.iter().map(|(name, volume)| (name.clone(), volume.writes.clone())).collect(),
            tags: state.images.iter().flat_map(|image| image.names.clone()).collect(),
        }
    }
}

/// Its connections have a small buffer, so that a client that does not read is
/// noticed after little.
fn listening(address: SocketAddr) -> std::io::Result<TcpListener> {
    let socket = TcpSocket::new_v4()?;
    // On Windows this would let two programs have the port.
    #[cfg(unix)]
    socket.set_reuseaddr(true)?;
    socket.set_send_buffer_size(64 << 10)?;
    socket.bind(address)?;
    socket.listen(1024)
}
fn digest(text: &str) -> String {
    Sha256::digest(text).iter().map(|byte| format!("{byte:02x}")).collect()
}
fn with_tag(name: &str) -> String {
    let name = ["docker.io/library/", "docker.io/"].iter().find_map(|hub| name.strip_prefix(hub)).unwrap_or(name);
    match name.rsplit('/').next().unwrap().contains(':') {
        true => name.to_owned(),
        false => format!("{name}:latest"),
    }
}

struct Fault {
    request: String,
    left: usize,
    when: When,
    how: How,
}
struct Stored {
    id: String,
    names: Vec<String>,
    image: Image,
    helper: bool,
}
struct Network {
    id: String,
    name: String,
    labels: Value,
    subnet: String,
    ipv6: bool,
    built_in: bool,
}
struct Volume {
    labels: Value,
    writes: Vec<String>,
    owner: (u64, u64),
    /// When its folder was changed, in seconds since 1970.
    changed: u64,
}
const LONG_AGO: u64 = 1_767_225_600;
#[derive(Clone, Default)]
struct Endpoint {
    /// Empty until the container starts.
    network: String,
    address: String,
    link_local: Vec<String>,
}
struct Mounted {
    volume: String,
    target: String,
    anonymous: bool,
}
/// Somebody who is attached.
struct Client {
    pieces: mpsc::Sender<(u8, Vec<u8>)>,
    /// Ends when all pieces are in the connection, or the client is gone.
    done: oneshot::Receiver<()>,
}
struct Container {
    id: String,
    name: String,
    image: String,
    /// The body of its creation, with what the image and the engine add.
    config: Value,
    command: Vec<String>,
    running: bool,
    started: usize,
    exit_code: i64,
    out_of_memory: bool,
    error: String,
    networks: BTreeMap<String, Endpoint>,
    mounts: Vec<Mounted>,
    files: BTreeMap<String, Node>,
    writes: Vec<String>,
    clients: Vec<Client>,
    input: Option<mpsc::Sender<Vec<u8>>>,
    unread: Option<mpsc::Receiver<Vec<u8>>>,
    term: CancellationToken,
    kill: CancellationToken,
    removing: bool,
    /// Its process has ended and a client has not got all of its output: until
    /// then every request about it waits, and lists still say that it runs.
    locked: bool,
    /// It takes connections on the port that it is asked for, or on another one.
    listens: bool,
    listens_elsewhere: bool,
    /// Of an outer helper: takes the connections of services.
    calls: Option<mpsc::UnboundedSender<helper::Outgoing>>,
}

struct State {
    /// `None`: it is off.
    door: Option<TcpListener>,
    /// The connections since the engine was last switched on.
    epoch: CancellationToken,
    made: u64,
    port: u16,
    info: Value,
    version: Value,
    images: Vec<Stored>,
    registry: Vec<(String, Image)>,
    containers: Vec<Container>,
    networks: Vec<Network>,
    volumes: BTreeMap<String, Volume>,
    /// Who root of a container is on the computer. All owners here are those
    /// that the computer sees, as in the answers of the engine.
    first_id: u64,
    /// `FakeEngine::shows_empty_images_otherwise`.
    hides_empty_images: bool,
    /// ID to how often a container has ended, and how the last time; also of
    /// one that is gone.
    ends: BTreeMap<String, (usize, i64)>,
    says: BTreeMap<String, (String, Option<i64>)>,
    apart: bool,
    rootless: Option<(Ipv4Addr, bool)>,
    faults: Vec<Fault>,
    requests: Vec<String>,
    create_bodies: Vec<Value>,
}
struct Core {
    address: SocketAddr,
    /// A connection over the port, so that nobody else gets it while the engine
    /// is off. A socket that is bound and does not listen would do that too, but
    /// on macOS connections to it wait instead of being refused.
    _port: (TcpStream, TcpStream),
    alive: CancellationToken,
    /// Sent after each change that somebody may wait for.
    changed: watch::Sender<()>,
    released: watch::Sender<()>,
    state: Mutex<State>,
}

/// An answer. `Err` has the same form, so that a refusal ends a function.
struct Reply {
    status: u16,
    headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
}
type Answer = Result<Reply, Reply>;
fn told(status: u16, body: Value) -> Reply {
    let headers = vec![("Content-Type", "application/json".to_owned())];
    Reply { status, headers, body: format!("{body}\n").into_bytes() }
}
fn done(status: u16) -> Reply {
    Reply { status, headers: Vec::new(), body: Vec::new() }
}
fn no(status: u16, message: impl std::fmt::Display) -> Reply {
    told(status, json!({"message": message.to_string()}))
}

struct Request {
    method: String,
    /// The parts of the path without the version.
    path: Vec<String>,
    query: BTreeMap<String, String>,
    body: Vec<u8>,
}
impl Request {
    fn json(&self) -> Result<Value, Reply> {
        match self.body.is_empty() {
            true => Ok(json!({})),
            false => serde_json::from_slice(&self.body).map_err(|error| no(400, error)),
        }
    }
    fn is(&self, name: &str) -> bool {
        self.query.get(name).is_some_and(|value| !["", "0", "false"].contains(&value.as_str()))
    }
    fn text(&self, name: &str) -> &str {
        self.query.get(name).map_or("", String::as_str)
    }
}

/// Whether `filters` of a list takes something with this name and these labels.
fn listed(request: &Request, name: &str, labels: &Value) -> Result<bool, Reply> {
    let filters: BTreeMap<String, Value> = match request.text("filters") {
        "" => BTreeMap::new(),
        text => serde_json::from_str(text).map_err(|error| no(400, error))?,
    };
    let mut fits = true;
    for (kind, values) in filters {
        // An older form is a map of each value to true.
        let values: Vec<String> = match values {
            Value::Array(values) => values.iter().filter_map(|value| value.as_str().map(str::to_owned)).collect(),
            Value::Object(values) => values.keys().cloned().collect(),
            _ => return Err(no(400, "invalid filter")),
        };
        let has = |value: &String| match value.split_once('=') {
            Some((key, value)) => labels[key] == *value,
            None => labels.get(value).is_some(),
        };
        fits &= match kind.as_str() {
            "label" => values.iter().all(has),
            "name" => values.iter().any(|value| name.contains(value.as_str())),
            kind => return Err(no(501, format!("the fake engine has no filter {kind}"))),
        };
    }
    Ok(fits)
}

impl Core {
    fn state(&self) -> MutexGuard<'_, State> {
        // A test that failed meanwhile has told why already.
        self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    /// Waits until `look` finds what it looks for.
    async fn until<T>(&self, mut look: impl FnMut(&mut State) -> Option<T>) -> T {
        let mut changed = self.changed.subscribe();
        loop {
            if let Some(found) = look(&mut self.state()) {
                return found;
            }
            let _ = changed.changed().await;
        }
    }

    // ---- a connection ----

    async fn serve(self: Arc<Self>, stream: TcpStream) {
        let mut stream = BufReader::new(stream);
        let Ok(Some(mut message)) = http::head(&mut stream).await else { return };
        if http::body(&mut stream, &mut message, http::Body::AsTold).await.is_err() {
            return;
        }
        let mut words = message.first.split(' ').map(str::to_owned);
        let (method, target) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
        let versioned = target.strip_prefix("/v1.").and_then(|rest| rest.split_once('/'));
        let (version, target) = match versioned {
            Some((version, rest)) => (version.parse().unwrap_or(0), format!("/{rest}")),
            // The newest, as in the answer of `/version`.
            None => (52, target),
        };
        let (path, query) = http::target(&target);
        let path = path.split('/').skip(1).map(str::to_owned).collect();
        let fault = {
            let mut state = self.state();
            let text = format!("{method} {target}");
            let counted = state.faults.iter_mut().filter(|fault| text.starts_with(&fault.request));
            counted.for_each(|fault| fault.left -= 1);
            let due = state.faults.iter().position(|fault| fault.left == 0);
            state.requests.push(text);
            due.map(|due| state.faults.remove(due))
        };
        let request = Request { method, path, query, body: message.body };
        let is_head = request.method == "HEAD";
        let parts: Vec<&str> = request.path.iter().map(String::as_str).collect();
        let is_attach = parts.last() == Some(&"attach");
        // Told apart from here on, since one comes before the change.
        let (before, after) = match fault {
            Some(fault) if fault.when == When::Before || is_attach => (Some(fault.how), None),
            fault => (None, fault.map(|fault| fault.how)),
        };
        if let Some(how) = before
            && !self.interfere(&mut stream, how).await
        {
            return;
        }
        self.unlocked(&parts, &request.body).await;
        let answer = match (request.method.as_str(), parts.as_slice()) {
            _ if version < 44 => {
                let text = format!(
                    "client version 1.{version} is too old. Minimum supported API version is 1.44, please upgrade your client to a newer version"
                );
                Err(no(400, text))
            }
            ("POST", ["containers", name, "attach"]) => match self.attached(name, &request) {
                Ok(attached) => return attached.serve(&self, stream).await,
                // In the headers of the stream that it would have been.
                Err(refusal) => {
                    let message: Value = serde_json::from_slice(&refusal.body).unwrap();
                    let headers = vec![("Content-Type", "application/vnd.docker.raw-stream".into())];
                    let body = format!("{}\r\n", message["message"].as_str().unwrap());
                    Err(Reply { status: refusal.status, headers, body: body.into_bytes() })
                }
            },
            ("POST", ["containers", name, "wait"]) => match self.end_of(name, request.text("condition")) {
                Ok(end) => {
                    // The headers say that the wait is there, long before its end.
                    let headers =
                        [("Content-Type", "application/json".into()), ("Transfer-Encoding", "chunked".into())];
                    if http::send(&mut stream, "HTTP/1.1 200 OK", &headers, b"").await.is_err() {
                        return;
                    }
                    let code = end.await;
                    if let Some(how) = after
                        && !self.interfere(&mut stream, how).await
                    {
                        return;
                    }
                    let body = format!("{{\"StatusCode\":{code}}}\n");
                    let _ = stream.write_all(format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len()).as_bytes()).await;
                    let _ = stream.shutdown().await;
                    return;
                }
                Err(refusal) => Err(refusal),
            },
            _ => self.answer(&request, &parts, version).await,
        };
        if let Some(how) = after
            && !self.interfere(&mut stream, how).await
        {
            return;
        }
        write(&mut stream, answer.unwrap_or_else(|refusal| refusal), is_head).await;
    }

    /// Waits for the lock of the container that a request is about.
    async fn unlocked(&self, path: &[&str], body: &[u8]) {
        let name = match path {
            ["containers", name, ..] => (*name).to_owned(),
            ["networks", _, "connect" | "disconnect"] => {
                let body: Value = serde_json::from_slice(body).unwrap_or_default();
                body["Container"].as_str().unwrap_or_default().to_owned()
            }
            _ => return,
        };
        self.until(|state| (!state.containers.iter().any(|one| one.is(&name) && one.locked)).then_some(())).await
    }

    /// Whether the request goes on after what was told to happen to it.
    async fn interfere(&self, stream: &mut BufReader<TcpStream>, how: How) -> bool {
        match how {
            How::Drop => {}
            How::Status(status, message) => write(stream, no(status, message), false).await,
            How::Answer(body) => write(stream, Reply { body, ..told(200, json!(null)) }, false).await,
            How::Slow(time) => {
                tokio::time::sleep(time).await;
                return true;
            }
            How::Hold => {
                let mut released = self.released.subscribe();
                tokio::select! {
                    _ = released.changed() => return true,
                    // Its end: nobody sends a second request here.
                    _ = stream.read_u8() => {}
                }
            }
        }
        false
    }

    async fn answer(self: &Arc<Self>, request: &Request, path: &[&str], version: u32) -> Answer {
        let method = request.method.as_str();
        match (method, path) {
            ("POST", ["containers", name, "start"]) => return self.begin(name),
            ("POST", ["containers", name, "stop"]) => {
                let grace = Duration::from_secs(request.text("t").parse().unwrap_or(10));
                return self.stop(name, grace).await;
            }
            ("POST", ["containers", name, "kill"]) => return self.kill(name, request.text("signal")).await,
            ("DELETE", ["containers", name]) => return self.remove(name, request.is("force"), request.is("v")).await,
            _ => {}
        }
        let mut state = self.state();
        let answer = match (method, path) {
            ("GET" | "HEAD", ["_ping"]) => Ok(Reply { body: b"OK".to_vec(), ..done(200) }),
            ("GET", ["info"]) => {
                let mut info = state.info.clone();
                if version < 49 {
                    info.as_object_mut().unwrap().remove("FirewallBackend");
                }
                Ok(told(200, info))
            }
            ("GET", ["version"]) => Ok(told(200, state.version.clone())),
            ("GET", ["containers", "json"]) => state.list(request),
            ("POST", ["containers", "create"]) => state.create(request),
            ("GET", ["containers", name, "json"]) => state.at(name).map(|at| told(200, state.inspect(at))),
            ("GET", ["containers", name, "stats"]) => state.stats(name),
            ("POST", ["containers", name, "update"]) => state.update(name, &request.json()?),
            ("POST", ["containers", name, "rename"]) => state.rename(name, request.text("name")),
            (_, ["containers", name, "archive"]) => state.archive(name, request),
            ("GET", ["networks"]) => state.list_networks(request),
            ("POST", ["networks", "create"]) => state.create_network(&request.json()?),
            ("GET", ["networks", name]) => state.network(name).map(|at| told(200, state.networks[at].json())),
            ("DELETE", ["networks", name]) => state.remove_network(name),
            ("POST", ["networks", name, "connect"]) => state.connect(name, &request.json()?),
            ("POST", ["networks", name, "disconnect"]) => state.disconnect(name, &request.json()?),
            ("POST", ["volumes", "create"]) => state.create_volume(&request.json()?),
            ("GET", ["volumes", name]) => match state.volumes.get(*name) {
                Some(volume) => Ok(told(200, volume.json(name))),
                None => Err(no(404, format!("get {name}: no such volume"))),
            },
            ("DELETE", ["volumes", name]) => state.remove_volume(name),
            ("GET", ["images", "json"]) => state.list_images(request),
            ("POST", ["images", "create"]) if request.text("fromSrc") == "-" => state.import(request),
            ("POST", ["images", "create"]) => state.pull(&format!("{}:{}", request.text("fromImage"), request.text("tag"))),
            ("POST", ["images", "load"]) => state.load(&request.body),
            ("GET", ["images", name @ .., "json"]) => {
                state.image(&name.join("/")).map(|at| told(200, state.images[at].json()))
            }
            ("POST", ["images", name @ .., "tag"]) => state.tag(&name.join("/"), request),
            ("DELETE", ["images", name @ ..]) => state.untag(&name.join("/")),
            _ => Err(no(501, format!("the fake engine does not know {method} /{}", path.join("/")))),
        };
        drop(state);
        self.changed.send_replace(());
        answer
    }

    // ---- processes ----

    fn runs(&self, id: &str) -> bool {
        self.state().containers.iter().any(|one| one.id == id && one.running)
    }
    /// Whether the service takes connections on `port`, and its open ports.
    fn serves(&self, id: &str, port: u16) -> (bool, Vec<u16>) {
        match self.state().containers.iter().find(|one| one.id == id && one.running) {
            Some(one) if one.listens => (true, vec![port]),
            Some(one) if one.listens_elsewhere => (false, vec![OTHER_PORT]),
            _ => (false, Vec::new()),
        }
    }

    fn begin(self: &Arc<Self>, name: &str) -> Answer {
        let mut state = self.state();
        let at = state.at(name)?;
        if state.containers[at].running {
            return Err(done(304));
        }
        if let Err((status, reason)) = state.join_networks(at) {
            let container = &mut state.containers[at];
            container.exit_code = if container.exit_code == 0 { 128 } else { container.exit_code };
            container.error = reason.clone();
            container.clients.clear();
            if container.config["HostConfig"]["AutoRemove"] == true {
                state.forget(at, true);
            }
            drop(state);
            self.changed.send_replace(());
            return Err(no(status, reason));
        }
        let image = state.images.iter().find(|image| image.id == state.containers[at].image);
        // The image may be gone; a container keeps what it needs of it.
        let (app, is_helper) = image.map_or((App::default(), false), |image| (image.image.app.clone(), image.helper));
        let used =
            [&state.containers[at].mounts].into_iter().flatten().map(|mount| mount.volume.clone()).collect::<Vec<_>>();
        let container = &mut state.containers[at];
        container.running = true;
        container.started += 1;
        container.exit_code = 0;
        container.out_of_memory = false;
        container.error.clear();
        (container.term, container.kill) = Default::default();
        let input = container.unread.take().unwrap();
        let (id, kill, command) = (container.id.clone(), container.kill.clone(), container.command.clone());
        if !is_helper {
            let line = format!("start {}", container.started);
            container.write(line.clone());
            for name in used {
                state.volumes.get_mut(&name).unwrap().writes.push(line.clone());
            }
        }
        drop(state);
        let core = self.clone();
        tokio::spawn(async move {
            let program = async {
                match is_helper {
                    true => core.helper(&id, &command, input).await,
                    false => core.app(&id, app).await,
                }
            };
            let life = async {
                let (code, killed) = tokio::select! {
                    biased;
                    _ = kill.cancelled() => (137, true),
                    code = program => (code, false),
                };
                core.end(&id, code, code == 137 && !killed).await;
            };
            core.alive.run_until_cancelled(life).await
        });
        self.changed.send_replace(());
        Ok(done(204))
    }

    /// The container has ended once everybody who is attached has got all of
    /// its output or is gone: until then a real engine calls it running too.
    async fn end(&self, id: &str, code: i64, out_of_memory: bool) {
        loop {
            let clients = {
                let mut state = self.state();
                let Ok(at) = state.at(id) else { return };
                let container = &mut state.containers[at];
                container.locked = true;
                let clients = std::mem::take(&mut container.clients);
                if clients.is_empty() {
                    (container.running, container.locked) = (false, false);
                    container.exit_code = code;
                    container.out_of_memory = out_of_memory;
                    (container.listens, container.listens_elsewhere, container.calls) = Default::default();
                    container.open_input();
                    container.networks.values_mut().for_each(|endpoint| endpoint.address.clear());
                    let removes = container.config["HostConfig"]["AutoRemove"] == true;
                    let ends = state.ends.entry(id.to_owned()).or_default();
                    *ends = (ends.0 + 1, code);
                    if removes {
                        state.forget(at, true);
                    }
                    break;
                }
                clients
            };
            for client in clients {
                drop(client.pieces);
                let _ = client.done.await;
            }
        }
        self.changed.send_replace(());
    }

    /// Standard output (1) or standard error (2). Whoever is not attached yet
    /// misses it, and waits for everybody who is.
    async fn write(&self, id: &str, stream: u8, bytes: &[u8]) {
        for piece in bytes.chunks(16 << 10) {
            let clients: Vec<_> = {
                let state = self.state();
                let Ok(at) = state.at(id) else { return };
                state.containers[at].clients.iter().map(|client| client.pieces.clone()).collect()
            };
            for client in clients {
                let _ = client.send((stream, piece.to_vec())).await;
            }
        }
    }

    async fn app(&self, id: &str, app: App) -> i64 {
        let term = self.with(id, |container| {
            container.listens_elsewhere = app.ready_after.is_none();
            container.term.clone()
        });
        let ready = async {
            if let Some(after) = app.ready_after {
                tokio::time::sleep(after).await;
                self.with(id, |container| container.listens = true);
            }
            std::future::pending::<()>().await
        };
        let calls = futures_util::future::join_all(app.connects.into_iter().map(|(target, bytes)| async move {
            let told = self.call(id, &target, bytes).await;
            self.with(id, |container| container.write(format!("{target} {told}")));
        }));
        let life = async {
            self.write(id, 1, &app.prints).await;
            match app.exits_after {
                Some((after, code)) => {
                    tokio::time::sleep(after).await;
                    code
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = async { tokio::join!(ready, calls) } => unreachable!("`ready` stays"),
            code = life => code,
            _ = term.cancelled(), if app.obeys_term => 0,
        }
    }

    /// Changes a container that is there, since its process runs.
    fn with<T>(&self, id: &str, change: impl FnOnce(&mut Container) -> T) -> T {
        let found = {
            let mut state = self.state();
            let at = state.at(id).ok().expect("a container stays while its process runs");
            change(&mut state.containers[at])
        };
        self.changed.send_replace(());
        found
    }

    /// The service connects to the address that `target` has in its hosts, where
    /// an outer helper has to listen in the same network.
    async fn call(&self, id: &str, target: &str, bytes: Vec<u8>) -> String {
        let (told, said) = oneshot::channel();
        let sent = {
            let state = self.state();
            let at = state.at(id).ok().unwrap();
            let own = &state.containers[at];
            let hosts = own.config["HostConfig"]["ExtraHosts"].as_array().cloned().unwrap_or_default();
            let address =
                hosts.iter().find_map(|host| host.as_str()?.strip_prefix(target)?.strip_prefix(':').map(str::to_owned));
            let helper = address.and_then(|address| {
                state.containers.iter().find(|one| {
                    let listens = one.command.iter().any(|word| word.starts_with(&format!("{address}:")));
                    let same = own.networks.values().any(|mine| {
                        !mine.link_local.is_empty() && one.networks.values().any(|other| other.network == mine.network)
                    });
                    one.running && listens && same
                })
            });
            let calls = helper.and_then(|helper| helper.calls.clone());
            calls.is_some_and(|calls| calls.send(helper::Outgoing { target: target.into(), bytes, told }).is_ok())
        };
        match sent {
            true => said.await.unwrap_or_else(|_| "reset".into()),
            false => "failed".into(),
        }
    }

    async fn helper(&self, id: &str, command: &[String], mut input: mpsc::Receiver<Vec<u8>>) -> i64 {
        let words: Vec<&str> = command.iter().skip(1).map(String::as_str).collect();
        let (term, endpoint, mode) = self.with(id, |container| {
            let mode = container.config["HostConfig"]["NetworkMode"].as_str().unwrap().to_owned();
            (container.term.clone(), container.networks.values().next().cloned().unwrap_or_default(), mode)
        });
        let scripted = words.first().and_then(|role| self.state().says.get(*role).cloned());
        let role = async {
            if let Some((text, status)) = scripted {
                self.write(id, 1, text.as_bytes()).await;
                return match status {
                    Some(status) => (status, ""),
                    None => std::future::pending().await,
                };
            }
            let (output, mut pieces) = mpsc::unbounded_channel::<Vec<u8>>();
            let writing = async {
                while let Some(piece) = pieces.recv().await {
                    self.write(id, 1, &piece).await;
                }
                std::future::pending().await
            };
            match words.as_slice() {
                ["machine"] => {
                    let text = "boot_id 0fa4e000-0000-4000-8000-000000000000\nmem_available_kib 8388608\n";
                    self.write(id, 1, text.as_bytes()).await;
                    (0, "")
                }
                ["routes"] => {
                    let text = self.state().routes(mode == "host");
                    self.write(id, 1, text.as_bytes()).await;
                    (0, "")
                }
                ["receive" | "send", ..] if endpoint.address.is_empty() => (1, "no network has an IPv4 address"),
                ["receive", port] => {
                    self.write(id, 1, format!("ready {}:{port}\n", endpoint.address).as_bytes()).await;
                    (if input.recv().await.is_none() { 0 } else { 3 }, "")
                }
                ["send", target, wait] if wait.parse().is_ok_and(|wait: u32| (4000..=60_000).contains(&wait)) => {
                    self.write(id, 1, format!("ready {}:40000\n", endpoint.address).as_bytes()).await;
                    let gateway = self.state().rootless.filter(|(_, reached)| *reached).and_then(|(network, _)| {
                        target.strip_prefix(&format!("{}:", Ipv4Addr::from_bits(network.to_bits() + 2)))
                    });
                    let result = match gateway {
                        Some(port) => match TcpStream::connect(format!("127.0.0.1:{port}")).await {
                            Ok(_) => "connected",
                            Err(_) => "failed",
                        },
                        None => self.state().reached(&endpoint, target),
                    };
                    self.write(id, 1, format!("result {result}\n").as_bytes()).await;
                    (0, "")
                }
                ["inner", port] if port.parse::<u16>().is_ok() => {
                    let service = mode.strip_prefix("container:").unwrap_or(id).to_owned();
                    let service = self
                        .state()
                        .containers
                        .iter()
                        .find(|one| one.is(&service))
                        .map_or(service, |one| one.id.clone());
                    let streams = helper::Streams { input, output };
                    tokio::select! {
                        end = helper::inner(self, &service, port.parse().unwrap(), streams) => end,
                        end = writing => end,
                    }
                }
                ["outer", targets @ ..] if !targets.is_empty() => {
                    let has =
                        |target: &&str| endpoint.link_local.iter().any(|own| target.starts_with(&format!("{own}:")));
                    if !targets.iter().all(has) {
                        return (1, "listen for a connection target");
                    }
                    let (calls, called) = mpsc::unbounded_channel();
                    self.with(id, |container| container.calls = Some(calls));
                    let streams = helper::Streams { input, output };
                    tokio::select! {
                        end = helper::outer(called, streams) => end,
                        end = writing => end,
                    }
                }
                _ => (2, "usage"),
            }
        };
        let (status, line) = tokio::select! {
            end = role => end,
            _ = term.cancelled() => (0, ""),
        };
        if !line.is_empty() {
            self.write(id, 2, format!("hamn-helper: {line}\n").as_bytes()).await;
        }
        status
    }

    /// Until it does not run, whatever keeps it.
    async fn ended(&self, id: &str) {
        self.until(|state| state.at(id).map_or(true, |at| !state.containers[at].running).then_some(())).await
    }
    fn end_of<'a>(&'a self, name: &str, condition: &str) -> Result<impl Future<Output = i64> + use<'a>, Reply> {
        let state = self.state();
        let at = state.at(name)?;
        let (id, created) = (state.containers[at].id.clone(), state.containers[at].started == 0);
        let (ends, code) = state.ends.get(&id).copied().unwrap_or_default();
        let condition = condition.to_owned();
        if !["", "not-running", "next-exit", "removed"].contains(&condition.as_str()) {
            return Err(no(400, format!("invalid condition: \"{condition}\"")));
        }
        Ok(async move {
            self.until(|state| {
                let there = state.containers.iter().find(|one| one.id == id);
                let over = match condition.as_str() {
                    "next-exit" => state.ends.get(&id).is_some_and(|now| now.0 > ends),
                    "removed" => there.is_none(),
                    _ => there.is_none_or(|one| !one.running),
                };
                over.then(|| {
                    if created && !state.ends.contains_key(&id) {
                        0
                    } else {
                        state.ends.get(&id).map_or(code, |now| now.1)
                    }
                })
            })
            .await
        })
    }
    async fn stop(&self, name: &str, grace: Duration) -> Answer {
        let (id, term, kill) = self.state().signals(name)?.ok_or_else(|| done(304))?;
        term.cancel();
        if tokio::time::timeout(grace, self.ended(&id)).await.is_err() {
            kill.cancel();
            self.ended(&id).await;
        }
        Ok(done(204))
    }
    async fn kill(&self, name: &str, signal: &str) -> Answer {
        let signals = self
            .state()
            .signals(name)
            .map_err(|_| no(404, format!("cannot kill container: {name}: No such container: {name}")))?;
        let (id, term, kill) = signals
            .ok_or_else(|| no(409, format!("cannot kill container: {name}: container {name} is not running")))?;
        match signal.trim_start_matches("SIG") {
            "" | "KILL" | "9" => {
                kill.cancel();
                self.ended(&id).await;
            }
            "TERM" | "15" => term.cancel(),
            signal => return Err(no(501, format!("the fake engine has no signal {signal}"))),
        }
        Ok(done(204))
    }
    async fn remove(&self, name: &str, force: bool, volumes: bool) -> Answer {
        let (id, running, kill) = {
            let mut state = self.state();
            let at = state.at(name)?;
            let container = &mut state.containers[at];
            if container.removing {
                return Err(no(409, format!("removal of container {name} is already in progress")));
            }
            if container.running && !force {
                return Err(no(
                    409,
                    format!(
                        "cannot remove container \"{name}\": container is running: stop the container before removing or force remove"
                    ),
                ));
            }
            container.removing = true;
            (container.id.clone(), container.running, container.kill.clone())
        };
        if running {
            kill.cancel();
            self.ended(&id).await;
        }
        let mut state = self.state();
        // One that removes itself may have been quicker.
        if let Ok(at) = state.at(&id) {
            state.forget(at, volumes);
        }
        drop(state);
        self.changed.send_replace(());
        Ok(done(204))
    }

    fn attached(&self, name: &str, request: &Request) -> Result<Attached, Reply> {
        let mut state = self.state();
        let at = state.at(name)?;
        let container = &mut state.containers[at];
        let (pieces, unsent) = mpsc::channel(1);
        let (sent, done) = oneshot::channel();
        // One that does not run says something at its next start.
        container.clients.push(Client { pieces, done });
        let once = container.config["StdinOnce"] == true;
        let input = container.input.clone().filter(|_| request.is("stdin"));
        Ok(Attached { id: container.id.clone(), once: once && input.is_some(), input, unsent, sent })
    }
}

/// The engine's side of one attachment.
struct Attached {
    id: String,
    /// The container's standard input ends when this client's does.
    once: bool,
    input: Option<mpsc::Sender<Vec<u8>>>,
    unsent: mpsc::Receiver<(u8, Vec<u8>)>,
    sent: oneshot::Sender<()>,
}
impl Attached {
    async fn serve(mut self, core: &Core, mut stream: BufReader<TcpStream>) {
        let headers = [
            ("Content-Type", "application/vnd.docker.multiplexed-stream".into()),
            ("Connection", "Upgrade".into()),
            ("Upgrade", "tcp".into()),
        ];
        if http::send(&mut stream, "HTTP/1.1 101 UPGRADED", &headers, b"").await.is_err() {
            return;
        }
        let (mut from, mut to) = tokio::io::split(stream);
        let writing = async {
            while let Some((stream, piece)) = self.unsent.recv().await {
                let header = [[stream, 0, 0, 0], (piece.len() as u32).to_be_bytes()].concat();
                if to.write_all(&[header, piece].concat()).await.is_err() {
                    break;
                }
            }
            let _ = to.shutdown().await;
            drop((self.unsent, self.sent));
        };
        let reading = async {
            let mut bytes = vec![0; 64 << 10];
            while let Ok(count @ 1..) = from.read(&mut bytes).await {
                if let Some(input) = &self.input {
                    let _ = input.send(bytes[..count].to_vec()).await;
                }
            }
            if self.once {
                let mut state = core.state();
                if let Some(container) = state.containers.iter_mut().find(|one| one.id == self.id) {
                    container.input = None;
                }
            }
            drop(self.input);
        };
        tokio::join!(writing, reading);
    }
}

async fn write(stream: &mut BufReader<TcpStream>, mut reply: Reply, is_head: bool) {
    let first = format!("HTTP/1.1 {} Fake", reply.status);
    reply.headers.push(("Api-Version", "1.52".into()));
    reply.headers.push(("Connection", "close".into()));
    if ![204, 304].contains(&reply.status) {
        reply.headers.push(("Content-Length", reply.body.len().to_string()));
    }
    let body: &[u8] = if is_head { b"" } else { &reply.body };
    let _ = http::send(stream, &first, &reply.headers, body).await;
    let _ = stream.shutdown().await;
}

// ---- what is there ----

impl Container {
    fn is(&self, name: &str) -> bool {
        self.id == name || self.name == name.trim_start_matches('/')
    }
    /// A line in the root disk, which is the name of a file.
    fn write(&mut self, line: String) {
        self.files.insert(format!("/{line}"), Node::File(String::new()));
        self.writes.push(line);
    }
    fn labels(&self) -> &Value {
        &self.config["Labels"]
    }
    /// A fresh standard input for the next start, when it has one at all.
    fn open_input(&mut self) {
        let (input, unread) = mpsc::channel(4);
        self.input = (self.config["OpenStdin"] == true).then_some(input);
        self.unread = Some(unread);
    }
    fn state(&self) -> &'static str {
        match (self.running, self.started) {
            (true, _) => "running",
            (false, 0) => "created",
            _ => "exited",
        }
    }
    /// A list says less than an inspection.
    fn networks(&self, whole: bool) -> Value {
        let networks = self.networks.iter().map(|(name, endpoint)| {
            let own = match (endpoint.link_local.as_slice(), whole) {
                ([], _) => Value::Null,
                (_, false) => json!({}),
                (addresses, true) => json!({"LinkLocalIPs": addresses}),
            };
            (name.clone(), json!({"IPAMConfig": own, "NetworkID": endpoint.network, "IPAddress": endpoint.address}))
        });
        Value::Object(networks.collect())
    }
    fn mounts(&self) -> Value {
        let mounts = self.mounts.iter().map(|mount| {
            json!({
                "Type": "volume", "Name": mount.volume, "Destination": mount.target, "Driver": "local", "Mode": "z",
                "RW": true, "Propagation": "", "Source": format!("/var/lib/docker/volumes/{}/_data", mount.volume),
            })
        });
        mounts.collect()
    }
}
impl Network {
    fn json(&self) -> Value {
        let ranges = if self.subnet.is_empty() { json!(null) } else { json!([{"Subnet": self.subnet}]) };
        json!({
            "Name": self.name, "Id": self.id, "Created": "2026-01-01T00:00:00Z", "Scope": "local",
            "Driver": if self.built_in && self.name != "bridge" { &self.name } else { "bridge" },
            "EnableIPv4": true, "EnableIPv6": self.ipv6, "Internal": false, "Attachable": false, "Ingress": false,
            "IPAM": {"Driver": "default", "Options": null, "Config": ranges},
            "Options": {}, "Labels": self.labels, "Containers": {},
        })
    }
}
impl Volume {
    fn json(&self, name: &str) -> Value {
        json!({
            "Name": name, "Driver": "local", "Labels": self.labels, "Options": null, "Scope": "local",
            "Mountpoint": format!("/var/lib/docker/volumes/{name}/_data"), "CreatedAt": "2026-01-01T00:00:00Z",
        })
    }
}
impl Stored {
    fn entrypoint(&self) -> Value {
        json!([if self.helper { "/hamn-helper" } else { "/app" }])
    }
    fn json(&self) -> Value {
        let volumes: serde_json::Map<_, _> = self.image.volumes.iter().map(|path| (path.clone(), json!({}))).collect();
        let layer = format!("sha256:{}", digest(if self.image.is_import_of_nothing { "" } else { &self.id }));
        json!({
            "Id": self.id, "RepoTags": self.names, "RepoDigests": [], "Created": "1970-01-01T00:00:00Z",
            "Architecture": self.image.architecture, "Os": "linux", "Size": 1,
            "Comment": if self.image.is_import_of_nothing { "Imported from -" } else { "" },
            "RootFS": {"Type": "layers", "Layers": [layer]},
            "Config": {
                "User": self.image.user, "Env": null, "Cmd": null,
                "Labels": if self.image.labels.is_empty() { Value::Null } else { json!(self.image.labels) },
                "Entrypoint": if self.image.has_command { self.entrypoint() } else { Value::Null },
                "Volumes": if volumes.is_empty() { Value::Null } else { Value::Object(volumes) },
            },
        })
    }
}

/// First address and the one after the last, of `10.1.2.0/28`.
fn range(subnet: &str) -> Option<(u64, u64)> {
    let (address, prefix) = subnet.split_once('/')?;
    let size = 1u64 << (32 - prefix.parse::<u32>().ok().filter(|prefix| *prefix <= 32)?);
    let first = u64::from(address.parse::<Ipv4Addr>().ok()?.to_bits()) / size * size;
    Some((first, first + size))
}
fn number(body: &Value, member: &str) -> i64 {
    body[member].as_i64().unwrap_or(0)
}
fn texts(value: &Value) -> Vec<String> {
    value.as_array().into_iter().flatten().filter_map(|text| text.as_str().map(str::to_owned)).collect()
}

impl State {
    fn new(port: u16) -> Self {
        let network = |name: &str, subnet: &str| Network {
            id: digest(&format!("{port} {name}")),
            name: name.into(),
            labels: json!({}),
            subnet: subnet.into(),
            ipv6: false,
            built_in: true,
        };
        Self {
            door: None,
            epoch: CancellationToken::new(),
            made: 0,
            port,
            info: json!({
                "ID": format!("fa4e0000-0000-4000-8000-0000{port:08x}"), "Name": "fake", "OSType": "linux",
                "Architecture": "aarch64", "OperatingSystem": "Ubuntu 24.04.4 LTS", "KernelVersion": "6.8.0-139-generic",
                "NCPU": 2, "MemTotal": 3_040_645_120u64, "MemoryLimit": true, "SwapLimit": true, "CpuCfsPeriod": true,
                "CpuCfsQuota": true, "PidsLimit": true, "CgroupDriver": "systemd", "CgroupVersion": "2",
                "Driver": "overlayfs", "DriverStatus": [["driver-type", "io.containerd.snapshotter.v1"]],
                "LiveRestoreEnabled": false, "ServerVersion": "29.1.3", "FirewallBackend": {"Driver": "iptables"},
                "SecurityOptions": ["name=apparmor", "name=seccomp,profile=builtin", "name=cgroupns"],
                "DockerRootDir": "/var/lib/docker",
            }),
            version: json!({
                "Version": "29.1.3", "ApiVersion": "1.52", "MinAPIVersion": "1.44", "Os": "linux", "Arch": "arm64",
                "KernelVersion": "6.8.0-139-generic", "Platform": {"Name": ""}, "Components": [],
            }),
            images: Vec::new(),
            registry: Vec::new(),
            containers: Vec::new(),
            networks: vec![network("bridge", "172.17.0.0/16"), network("host", ""), network("none", "")],
            volumes: BTreeMap::new(),
            first_id: 0,
            hides_empty_images: false,
            ends: BTreeMap::new(),
            says: BTreeMap::new(),
            apart: true,
            rootless: None,
            faults: Vec::new(),
            requests: Vec::new(),
            create_bodies: Vec::new(),
        }
    }
    /// 64 hex digits that nothing else has.
    fn id(&mut self, kind: &str) -> String {
        self.made += 1;
        digest(&format!("{} {kind} {}", self.port, self.made))
    }
    fn at(&self, name: &str) -> Result<usize, Reply> {
        self.containers.iter().position(|one| one.is(name)).ok_or_else(|| no(404, format!("No such container: {name}")))
    }
    fn signals(&self, name: &str) -> Result<Option<(String, CancellationToken, CancellationToken)>, Reply> {
        let one = &self.containers[self.at(name)?];
        Ok(one.running.then(|| (one.id.clone(), one.term.clone(), one.kill.clone())))
    }
    fn forget(&mut self, at: usize, volumes: bool) {
        for mount in self.containers.remove(at).mounts {
            let is_used = self.containers.iter().any(|one| one.mounts.iter().any(|there| there.volume == mount.volume));
            if volumes && mount.anonymous && !is_used {
                self.volumes.remove(&mount.volume);
            }
        }
    }

    // ---- containers ----

    fn list(&self, request: &Request) -> Answer {
        let mut found = Vec::new();
        for one in &self.containers {
            if (one.running || request.is("all")) && listed(request, &format!("/{}", one.name), one.labels())? {
                found.push(json!({
                    "Id": one.id, "Names": [format!("/{}", one.name)], "Image": one.config["Image"], "ImageID": one.image,
                    "Command": one.command.join(" "), "Created": 1_767_225_600, "Ports": [], "Labels": one.labels(),
                    "State": one.state(), "Status": one.state(), "Mounts": one.mounts(),
                    "HostConfig": {"NetworkMode": one.config["HostConfig"]["NetworkMode"]},
                    "NetworkSettings": {"Networks": one.networks(false)},
                }));
            }
        }
        Ok(told(200, Value::Array(found)))
    }

    fn inspect(&self, at: usize) -> Value {
        let one = &self.containers[at];
        let mut config = one.config.clone();
        let host = config.as_object_mut().unwrap().remove("HostConfig");
        config.as_object_mut().unwrap().remove("NetworkingConfig");
        let time = if one.started == 0 { "0001-01-01T00:00:00Z" } else { "2026-01-01T00:00:00Z" };
        json!({
            "Id": one.id, "Name": format!("/{}", one.name), "Created": "2026-01-01T00:00:00Z", "Image": one.image,
            "Path": one.command[0], "Args": one.command[1..], "RestartCount": 0, "Driver": "overlayfs", "Platform": "linux",
            "State": {
                "Status": one.state(), "Running": one.running, "Paused": false, "Restarting": false, "Dead": false,
                "OOMKilled": one.out_of_memory, "Pid": if one.running { 4242 } else { 0 }, "ExitCode": one.exit_code,
                "Error": one.error, "StartedAt": time, "FinishedAt": time,
            },
            "HostConfig": host, "Config": config, "Mounts": one.mounts(), "NetworkSettings": {"Networks": one.networks(true)},
        })
    }

    fn enough_cpus(&self, limits: &Value) -> Result<(), Reply> {
        let count = self.info["NCPU"].as_i64().unwrap();
        match number(limits, "NanoCpus") > count * 1_000_000_000 {
            true => Err(no(
                400,
                format!("range of CPUs is from 0.01 to {count}.00, as there are only {count} CPUs available"),
            )),
            false => Ok(()),
        }
    }

    fn create(&mut self, request: &Request) -> Answer {
        let mut config = request.json()?;
        self.create_bodies.push(config.clone());
        let wanted = config["Image"].as_str().unwrap_or_default().to_owned();
        let image = self.image(&wanted).map_err(|_| no(404, format!("No such image: {}", with_tag(&wanted))))?;
        let image = &self.images[image];
        let platform = request.text("platform");
        if !platform.is_empty() && platform != format!("linux/{}", image.image.architecture) {
            let text = format!(
                "image with reference {wanted} was found but does not provide the specified platform ({platform})"
            );
            return Err(no(404, text));
        }
        let entrypoint = match &config["Entrypoint"] {
            Value::Null if image.image.has_command => texts(&image.entrypoint()),
            entrypoint => texts(entrypoint),
        };
        let command = [entrypoint.clone(), texts(&config["Cmd"])].concat();
        if command.is_empty() {
            return Err(no(400, "no command specified"));
        }
        self.enough_cpus(&config["HostConfig"])?;
        let mut memory = number(&config["HostConfig"], "Memory");
        if (1..6 << 20).contains(&memory) {
            return Err(no(400, "Minimum memory limit allowed is 6MB"));
        }
        let name = match request.text("name") {
            "" => format!("unnamed-{}", self.made),
            name => name.to_owned(),
        };
        if let Some(other) = self.containers.iter().find(|one| one.name == name) {
            let id = &other.id;
            return Err(no(
                409,
                format!(
                    "Conflict. The container name \"/{name}\" is already in use by container \"{id}\". You have to remove (or rename) that container to be able to reuse that name."
                ),
            ));
        }
        let mut warnings = Vec::new();
        if memory > 0 && self.info["MemoryLimit"] != true {
            memory = 0;
            warnings.push("Your kernel does not support memory limit capabilities or the cgroup is not mounted. Limitation discarded.");
        }

        let (image_id, contents) = (image.id.clone(), image.image.clone());
        let host = &mut config["HostConfig"];
        host["Memory"] = memory.into();
        host["MemorySwap"] = match number(host, "MemorySwap") {
            0 => memory * 2,
            swap => swap,
        }
        .into();
        host["NanoCpus"] = number(host, "NanoCpus").into();
        if host["RestartPolicy"]["Name"].as_str().unwrap_or_default().is_empty() {
            host["RestartPolicy"] = json!({"Name": "no", "MaximumRetryCount": 0});
        }
        host["AutoRemove"] = (host["AutoRemove"] == true).into();
        let mode = match host["NetworkMode"].as_str().unwrap_or_default() {
            "" | "default" => "bridge".to_owned(),
            mode => {
                match mode.strip_prefix("container:").and_then(|name| self.containers.iter().find(|one| one.is(name))) {
                    Some(other) => format!("container:{}", other.id),
                    None => mode.to_owned(),
                }
            }
        };
        host["NetworkMode"] = mode.clone().into();
        let mut networks: BTreeMap<String, Endpoint> = BTreeMap::new();
        if !mode.starts_with("container:") {
            networks.insert(mode, Endpoint::default());
            for (name, settings) in config["NetworkingConfig"]["EndpointsConfig"].as_object().into_iter().flatten() {
                networks.insert(
                    name.clone(),
                    Endpoint { link_local: texts(&settings["IPAMConfig"]["LinkLocalIPs"]), ..Default::default() },
                );
            }
        }

        let first = self.first_id;
        let mut files = BTreeMap::new();
        for (path, node) in contents.files {
            folders_above(&mut files, &path, first);
            files.insert(path, match node {
                Node::Folder(user, group) => Node::Folder(first + user, first + group),
                node => node,
            });
        }
        let mounts = config["HostConfig"]["Mounts"].as_array().cloned().unwrap_or_default();
        let mut wanted: Vec<(String, String, bool)> = Vec::new();
        for mount in &mounts {
            if mount["Type"] != "volume" {
                return Err(no(501, "the fake engine mounts only volumes"));
            }
            let text = |member: &str| mount[member].as_str().unwrap_or_default().to_owned();
            wanted.push((text("Target"), text("Source"), mount["VolumeOptions"]["NoCopy"] != true));
        }
        let declared = config["Volumes"].as_object().into_iter().flat_map(|volumes| volumes.keys().cloned());
        for path in declared.chain(contents.volumes) {
            if !wanted.iter().any(|(target, ..)| *target == path) {
                wanted.push((path, String::new(), true));
            }
        }
        let mut mounts = Vec::new();
        for (target, source, copies) in wanted {
            let anonymous = source.is_empty();
            let volume = if anonymous { self.id("volume") } else { source };
            let place = resolved(&files, &target, true)?;
            folders_above(&mut files, &place, first);
            let folder = files.entry(place).or_insert(Node::Folder(first, first)).clone();
            let is_new = !self.volumes.contains_key(&volume);
            let labels = if anonymous { json!({"com.docker.volume.anonymous": ""}) } else { Value::Null };
            let there =
                self.volumes.entry(volume.clone()).or_insert(Volume { labels, writes: Vec::new(), owner: (first, first), changed: LONG_AGO });
            if let (true, true, Node::Folder(user, group)) = (copies, is_new || there.writes.is_empty(), folder) {
                there.owner = (user, group);
            }
            mounts.push(Mounted { volume, target, anonymous });
        }

        let members = config.as_object_mut().unwrap();
        if members.get("Entrypoint").is_none_or(Value::is_null) {
            members.insert("Entrypoint".into(), entrypoint.into());
        }
        if members.get("User").and_then(Value::as_str).unwrap_or_default().is_empty() {
            members.insert("User".into(), contents.user.into());
        }
        if !members.get("Labels").is_some_and(Value::is_object) {
            members.insert("Labels".into(), json!({}));
        }
        let id = self.id("container");
        let mut container = Container {
            id: id.clone(),
            name,
            image: image_id,
            config,
            command,
            running: false,
            started: 0,
            exit_code: 0,
            out_of_memory: false,
            error: String::new(),
            networks,
            mounts,
            files,
            writes: Vec::new(),
            clients: Vec::new(),
            input: None,
            unread: None,
            term: CancellationToken::new(),
            kill: CancellationToken::new(),
            removing: false,
            locked: false,
            listens: false,
            listens_elsewhere: false,
            calls: None,
        };
        container.open_input();
        self.containers.push(container);
        Ok(told(201, json!({"Id": id, "Warnings": warnings})))
    }

    /// Gives a container that starts its user and its networks.
    fn join_networks(&mut self, at: usize) -> Result<(), (u16, String)> {
        let one = &self.containers[at];
        let user = one.config["User"].as_str().unwrap().split(':').next().unwrap();
        let known = match one.files.get("/etc/passwd") {
            Some(Node::File(users)) => users.lines().any(|line| line.split(':').next() == Some(user)),
            _ => false,
        };
        if !(user.is_empty() || user == "root" || known || user.bytes().all(|byte| byte.is_ascii_digit())) {
            return Err((500, format!("unable to find user {user}: no matching entries in passwd file")));
        }
        let mode = one.config["HostConfig"]["NetworkMode"].as_str().unwrap();
        if let Some(other) = mode.strip_prefix("container:") {
            return match self.containers.iter().find(|one| one.is(other)) {
                Some(other) if other.running => Ok(()),
                Some(other) => {
                    let text = "cannot join network namespace of a non running container: container";
                    Err((409, format!("{text} {} is {}", other.name, other.state())))
                }
                None => Err((500, format!("joining network namespace of container: No such container: {other}"))),
            };
        }
        for key in one.networks.keys().cloned().collect::<Vec<_>>() {
            let known = self.containers[at].networks[&key].network.clone();
            let wanted = if known.is_empty() { key.clone() } else { known };
            let network = self
                .network(&wanted)
                .map_err(|_| (404, format!("failed to set up container networking: network {wanted} not found")))?;
            let (id, address) = (self.networks[network].id.clone(), self.free_address(network));
            let endpoint = self.containers[at].networks.get_mut(&key).unwrap();
            (endpoint.network, endpoint.address) = (id, address);
        }
        Ok(())
    }
    fn free_address(&self, network: usize) -> String {
        let network = &self.networks[network];
        let Some((first, end)) = range(&network.subnet) else { return String::new() };
        let mut used = self
            .containers
            .iter()
            .flat_map(|one| one.networks.values())
            .filter(|one| one.network == network.id)
            .map(|one| one.address.clone())
            .collect::<Vec<_>>();
        used.push(String::new());
        (first + 2..end - 1)
            .map(|address| Ipv4Addr::from_bits(address as u32).to_string())
            .find(|address| !used.contains(address))
            .unwrap()
    }

    fn stats(&self, name: &str) -> Answer {
        let one = &self.containers[self.at(name)?];
        let image = self.images.iter().find(|image| image.id == one.image).filter(|image| !image.helper);
        let used = image.map_or(1 << 20, |image| image.image.app.used_bytes);
        // Files that the kernel can drop are in it, as in the real number.
        let memory = json!({
            "usage": used + (3 << 20), "limit": one.config["HostConfig"]["Memory"],
            "stats": {"active_file": 1 << 20, "inactive_file": 2 << 20, "file": 3 << 20, "anon": used},
        });
        Ok(told(
            200,
            json!({
                "id": one.id, "name": format!("/{}", one.name), "os_type": "linux", "num_procs": 0,
                "read": "2026-01-01T00:00:00Z", "preread": "0001-01-01T00:00:00Z",
                "memory_stats": if one.running { memory } else { json!({}) }, "pids_stats": {}, "storage_stats": {},
            }),
        ))
    }

    fn update(&mut self, name: &str, body: &Value) -> Answer {
        let at = self.at(name)?;
        self.enough_cpus(body)?;
        let id = self.containers[at].id.clone();
        let host = &mut self.containers[at].config["HostConfig"];
        let (memory, swap, cpus) = (number(body, "Memory"), number(body, "MemorySwap"), number(body, "NanoCpus"));
        let kept = number(host, "MemorySwap");
        if memory > 0 && swap == 0 && kept > 0 && memory > kept {
            let text = "Memory limit should be smaller than already set memoryswap limit, update the memoryswap at the same time";
            return Err(no(409, format!("Cannot update container {id}: {text}")));
        }
        for (member, value) in [("Memory", memory), ("MemorySwap", swap), ("NanoCpus", cpus)] {
            if value != 0 {
                host[member] = value.into();
            }
        }
        if !body["RestartPolicy"]["Name"].as_str().unwrap_or_default().is_empty() {
            host["RestartPolicy"] = body["RestartPolicy"].clone();
        }
        Ok(told(200, json!({"Warnings": null})))
    }

    fn rename(&mut self, name: &str, new: &str) -> Answer {
        let at = self.at(name)?;
        if self.containers.iter().any(|one| one.name == new) {
            return Err(no(409, format!("Conflict. The container name \"/{new}\" is already in use")));
        }
        self.containers[at].name = new.to_owned();
        Ok(done(204))
    }

    // ---- networks ----

    fn network(&self, name: &str) -> Result<usize, Reply> {
        let found = self.networks.iter().position(|one| one.id == name || one.name == name);
        found.ok_or_else(|| no(404, format!("network {name} not found")))
    }
    fn list_networks(&self, request: &Request) -> Answer {
        let mut found = Vec::new();
        for one in &self.networks {
            if listed(request, &one.name, &one.labels)? {
                found.push(one.json());
            }
        }
        Ok(told(200, Value::Array(found)))
    }
    fn create_network(&mut self, body: &Value) -> Answer {
        let name = body["Name"].as_str().unwrap_or_default().to_owned();
        if self.networks.iter().any(|one| one.name == name) {
            return Err(no(409, format!("network with name {name} already exists")));
        }
        let overlaps = |subnet: &str| {
            let (first, end) = range(subnet)?;
            Some(
                self.networks.iter().filter_map(|one| range(&one.subnet)).any(|other| first < other.1 && other.0 < end),
            )
        };
        let subnet = match body["IPAM"]["Config"][0]["Subnet"].as_str() {
            Some(subnet) => subnet.to_owned(),
            None => (18..32)
                .map(|part| format!("172.{part}.0.0/16"))
                .find(|subnet| overlaps(subnet) == Some(false))
                .unwrap(),
        };
        match overlaps(&subnet) {
            None => return Err(no(400, format!("invalid subnet {subnet}"))),
            Some(true) => {
                return Err(no(403, "invalid pool request: Pool overlaps with other one on this address space"));
            }
            Some(false) => {}
        }
        let labels = if body["Labels"].is_object() { body["Labels"].clone() } else { json!({}) };
        let id = self.id("network");
        let ipv6 = body["EnableIPv6"] == true;
        self.networks.push(Network { id: id.clone(), name, labels, subnet, ipv6, built_in: false });
        Ok(told(201, json!({"Id": id, "Warning": ""})))
    }
    fn remove_network(&mut self, name: &str) -> Answer {
        let at = self.network(name)?;
        let (id, name) = (self.networks[at].id.clone(), self.networks[at].name.clone());
        if self.networks[at].built_in {
            return Err(no(403, format!("{name} is a pre-defined network and cannot be removed")));
        }
        // A container that does not run holds none.
        if let Some(user) =
            self.containers.iter().find(|one| one.running && one.networks.values().any(|end| end.network == id))
        {
            let text =
                format!("network {name} has active endpoints (name:\"{}\" id:\"{}\")", user.name, &user.id[..12]);
            return Err(no(403, format!("error while removing network: {text}")));
        }
        self.networks.remove(at);
        Ok(done(204))
    }
    fn connect(&mut self, name: &str, body: &Value) -> Answer {
        let at = self.at(body["Container"].as_str().unwrap_or_default())?;
        let link_local = texts(&body["EndpointConfig"]["IPAMConfig"]["LinkLocalIPs"]);
        let mut endpoint = Endpoint { link_local, ..Default::default() };
        let network = self.network(name);
        let running = self.containers[at].running;
        let key = match network {
            Ok(network) => {
                let key = self.networks[network].name.clone();
                if running {
                    if self.containers[at].networks.contains_key(&key) {
                        let text =
                            format!("endpoint with name {} already exists in network {key}", self.containers[at].name);
                        return Err(no(403, text));
                    }
                    (endpoint.network, endpoint.address) =
                        (self.networks[network].id.clone(), self.free_address(network));
                }
                key
            }
            Err(refusal) if running => return Err(refusal),
            // Only the next start looks whether it is there.
            Err(_) => name.to_owned(),
        };
        self.containers[at].networks.insert(key, endpoint);
        Ok(done(200))
    }
    fn disconnect(&mut self, name: &str, body: &Value) -> Answer {
        let at = self.at(body["Container"].as_str().unwrap_or_default())?;
        let network = self.network(name)?;
        let network = self.networks[network].name.clone();
        match self.containers[at].networks.remove(&network) {
            Some(_) => Ok(done(200)),
            None => {
                Err(no(500, format!("container {} is not connected to the network {network}", self.containers[at].id)))
            }
        }
    }
    /// What `hamn-helper routes` says, on the computer or in a network of its
    /// own.
    fn routes(&self, here: bool) -> String {
        let mut routes = vec!["127.0.0.0/8".to_owned(), "127.0.0.1/32".into()];
        if here {
            let (network, own) = match self.rootless {
                Some((network, _)) => (network, 100),
                None => (Ipv4Addr::new(192, 168, 64, 0), 9),
            };
            let own = Ipv4Addr::from_bits(network.to_bits() + own);
            routes.extend(["0.0.0.0/0".to_owned(), format!("{network}/24"), format!("{own}/32")]);
            for network in self.networks.iter().filter(|one| !one.subnet.is_empty()) {
                let first = range(&network.subnet).unwrap().0 as u32;
                routes.extend([network.subnet.clone(), format!("{}/32", Ipv4Addr::from_bits(first + 1))]);
            }
        }
        routes.iter().map(|route| format!("route {route}\n")).collect::<String>() + "end\n"
    }
    /// What `hamn-helper send` finds from the network of `own`.
    fn reached(&self, own: &Endpoint, target: &str) -> &'static str {
        let (address, port) = target.split_once(':').unwrap_or((target, ""));
        let there = |endpoint: &Endpoint| endpoint.address == address;
        let holder = self.containers.iter().find(|one| one.running && one.networks.values().any(there));
        let same = |one: &Container| one.networks.values().any(|other| there(other) && other.network == own.network);
        match holder {
            Some(one) if self.apart && !same(one) => "timeout",
            Some(one) if one.command[1..] == ["receive", port] => "connected",
            Some(_) => "failed",
            None => match self.networks.iter().find(|one| one.id == own.network).and_then(|one| range(&one.subnet)) {
                Some((first, end))
                    if address
                        .parse::<Ipv4Addr>()
                        .is_ok_and(|address| (first..end).contains(&address.to_bits().into())) =>
                {
                    "failed"
                }
                _ => "timeout",
            },
        }
    }

    // ---- volumes ----

    fn create_volume(&mut self, body: &Value) -> Answer {
        let name = match body["Name"].as_str().unwrap_or_default() {
            "" => self.id("volume"),
            name => name.to_owned(),
        };
        let owner = (self.first_id, self.first_id);
        let new = Volume { labels: body["Labels"].clone(), writes: Vec::new(), owner, changed: LONG_AGO };
        // One that is there stays as it is, and the answer does not say so.
        let volume = self.volumes.entry(name.clone()).or_insert(new);
        Ok(told(201, volume.json(&name)))
    }
    fn remove_volume(&mut self, name: &str) -> Answer {
        if !self.volumes.contains_key(name) {
            return Err(no(404, format!("get {name}: no such volume")));
        }
        if let Some(user) = self.containers.iter().find(|one| one.mounts.iter().any(|mount| mount.volume == name)) {
            return Err(no(409, format!("remove {name}: volume is in use - [{}]", user.id)));
        }
        self.volumes.remove(name);
        Ok(done(204))
    }

    // ---- images ----

    fn image(&self, name: &str) -> Result<usize, Reply> {
        let (full, id) = (with_tag(name), format!("sha256:{}", name.trim_start_matches("sha256:")));
        let found = self.images.iter().position(|image| image.id == id || image.names.contains(&full));
        found.ok_or_else(|| no(404, format!("No such image: {name}")))
    }
    /// By the filter `reference` for one repository, or else by `label` for one
    /// name with its value, which also finds an image without a name.
    fn list_images(&self, request: &Request) -> Answer {
        let filters: Value = serde_json::from_str(request.text("filters")).unwrap_or_default();
        let label = filters["label"][0].as_str().and_then(|label| label.split_once('='));
        let is_labelled = |image: &Stored| {
            label.is_some_and(|(name, value)| image.image.labels.get(name).is_some_and(|there| there == value))
        };
        let repository = filters["reference"][0].as_str().unwrap_or_default();
        let is_in = |name: &String| label.is_some() || name.strip_prefix(repository).is_some_and(|rest| rest.starts_with(':'));
        let named = self.images.iter().map(|image| (image, image.names.iter().filter(|name| is_in(name)).collect::<Vec<_>>()));
        let images = named.filter(|(image, names)| is_labelled(image) || !names.is_empty() && label.is_none()).map(|(image, names)| {
            json!({"Id": image.id, "ParentId": "", "RepoTags": names, "RepoDigests": [], "Created": 0, "Size": 0,
                   "SharedSize": -1, "Labels": {}, "Containers": -1})
        });
        Ok(told(200, images.collect()))
    }
    fn pull(&mut self, name: &str) -> Answer {
        let Some((name, image)) = self.registry.iter().find(|(there, _)| there == name).cloned() else {
            let why = "repository does not exist or may require 'docker login'";
            return Err(no(404, format!("pull access denied for {name}, {why}")));
        };
        let id = format!("sha256:{}", digest(&name));
        self.images.iter_mut().for_each(|image| image.names.retain(|there| *there != name));
        match self.images.iter_mut().find(|image| image.id == id) {
            Some(there) => there.names.push(name.clone()),
            None => self.images.push(Stored { id: id.clone(), names: vec![name.clone()], image, helper: false }),
        }
        let layer = json!({"status": "Downloading", "progressDetail": {"current": 1, "total": 2}, "id": "0011223344"});
        let steps = [json!({"status": format!("Pulling from {name}")}), layer, json!({"status": format!("Digest: {id}")})];
        let body = steps.iter().map(|step| format!("{step}\r\n")).collect::<String>().into_bytes();
        Ok(Reply { body, ..told(200, json!(null)) })
    }
    /// `docker import -c "LABEL name=value" - <repo>:<tag>` of no bytes. Each has an
    /// ID of its own, since the time is in it.
    fn import(&mut self, request: &Request) -> Answer {
        let tag = with_tag(&format!("{}:{}", request.text("repo"), request.text("tag")));
        let label = request.text("changes").strip_prefix("LABEL ").and_then(|label| label.split_once('='));
        let (name, value) = label.ok_or_else(|| no(400, "the fake engine knows only one LABEL"))?;
        let id = format!("sha256:{}", self.id("import"));
        self.images.iter_mut().for_each(|image| image.names.retain(|there| *there != tag));
        let labels = BTreeMap::from([(name.into(), value.into())]);
        let is_import_of_nothing = !self.hides_empty_images;
        let image = Image { has_command: false, labels, is_import_of_nothing, ..Image::default() };
        self.images.push(Stored { id: id.clone(), names: vec![tag], image, helper: false });
        Ok(told(200, json!({"status": id})))
    }
    fn tag(&mut self, name: &str, request: &Request) -> Answer {
        let at = self.image(name)?;
        let tag = with_tag(&format!("{}:{}", request.text("repo"), request.text("tag")));
        self.images.iter_mut().for_each(|image| image.names.retain(|there| *there != tag));
        self.images[at].names.push(tag);
        Ok(done(201))
    }
    fn untag(&mut self, name: &str) -> Answer {
        let at = self.image(name)?;
        let (tag, image) = (with_tag(name), &self.images[at]);
        let mut said = Vec::new();
        if !image.names.contains(&tag) && image.names.len() > 1 {
            let text = "(must be forced) - image is referenced in multiple repositories";
            return Err(no(409, format!("conflict: unable to delete {} {text}", &image.id[7..19])));
        }
        if image.names.len() > 1 {
            self.images[at].names.retain(|there| *there != tag);
            said.push(json!({"Untagged": tag}));
            return Ok(told(200, Value::Array(said)));
        }
        if let Some(user) = self.containers.iter().find(|one| one.image == image.id) {
            let text = format!("container {} is using its referenced image {}", &user.id[..12], &image.id[7..19]);
            return Err(no(
                409,
                format!("conflict: unable to remove repository reference \"{name}\" (must force) - {text}"),
            ));
        }
        let image = self.images.remove(at);
        said.extend(image.names.iter().map(|name| json!({"Untagged": name})));
        said.push(json!({"Deleted": image.id}));
        Ok(told(200, Value::Array(said)))
    }
    /// Takes the images that `helper_image` makes: one program, in a layout with
    /// an index.
    fn load(&mut self, tar: &[u8]) -> Answer {
        let mut files: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        let mut archive = tar::Archive::new(tar);
        let entries = archive.entries().map_err(|error| no(500, error))?;
        for entry in entries {
            let mut entry = entry.map_err(|error| no(500, error))?;
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            std::io::Read::read_to_end(&mut entry, files.entry(path).or_default()).map_err(|error| no(500, error))?;
        }
        let json = |path: &str| -> Result<Value, Reply> {
            serde_json::from_slice(files.get(path).ok_or_else(|| no(500, format!("no {path}")))?)
                .map_err(|error| no(500, error))
        };
        let blob = |digest: &Value| format!("blobs/{}", digest.as_str().unwrap_or_default().replace(':', "/"));
        let entry = &json("index.json")?["manifests"][0];
        let config = json(&blob(&json(&blob(&entry["digest"]))?["config"]["digest"]))?;
        let id = entry["digest"].as_str().unwrap().to_owned();
        let name = with_tag(entry["annotations"]["io.containerd.image.name"].as_str().unwrap_or_default());
        self.images.iter_mut().for_each(|image| image.names.retain(|there| *there != name));
        self.images.retain(|image| image.id != id);
        let contents = Image {
            architecture: if config["architecture"] == "amd64" { "amd64" } else { "arm64" },
            user: config["config"]["User"].as_str().unwrap_or_default().into(),
            ..Default::default()
        };
        let helper = config["config"]["Entrypoint"] == json!(["/hamn-helper"]);
        self.images.push(Stored { id, names: vec![name.clone()], image: contents, helper });
        Ok(told(200, json!({"stream": format!("Loaded image: {name}\n")})))
    }

    // ---- files ----

    fn archive(&mut self, name: &str, request: &Request) -> Answer {
        let at = self.at(name)?;
        let asked = request.text("path").to_owned();
        if asked.is_empty() {
            return Err(no(400, "bad parameter: pathcannot be empty"));
        }
        let missing = || no(404, format!("Could not find the file {asked} in container {name}"));
        let one = &self.containers[at];
        let mut roots = Vec::new();
        for mount in &one.mounts {
            roots.push((resolved(&one.files, &mount.target, true)?, mount.volume.clone()));
        }
        // What is at a resolved path: a volume hides the folder below it.
        let node = |path: &str| match roots.iter().find(|(root, _)| root == path) {
            Some((_, volume)) => {
                let (user, group) = self.volumes[volume].owner;
                Some(Node::Folder(user, group))
            }
            None if path == "/" => Some(Node::Folder(self.first_id, self.first_id)),
            None => one.files.get(path).cloned(),
        };
        // With a slash at its end a link is followed.
        let is_put = request.method == "PUT";
        let path = resolved(&one.files, &asked, is_put || asked.ends_with('/'))?;
        let found = node(&path).ok_or_else(missing)?;
        let last = asked.trim_end_matches('/').rsplit('/').next().unwrap().to_owned();
        if !is_put {
            let (mode, size, target) = match &found {
                Node::Folder(..) => (0x8000_01ed_u32, 4096, String::new()),
                // Where it leads in the end, not what is in it.
                Node::Link(_) => (0x0800_01ff, 9, resolved(&one.files, &path, true)?),
                Node::File(text) => (0o644, text.len(), String::new()),
            };
            let stat = json!({"name": last, "size": size, "mode": mode, "mtime": "2026-01-01T00:00:00Z", "linkTarget": target});
            let (mut entries, mut changed) = (vec![(last.clone(), found)], LONG_AGO);
            for (_, volume) in roots.iter().filter(|(root, _)| *root == path) {
                changed = self.volumes[volume].changed;
                entries.extend(
                    self.volumes[volume].writes.iter().map(|line| (format!("{last}/{line}"), Node::File(line.clone()))),
                );
            }
            if entries.len() == 1
                && matches!(entries[0].1, Node::Folder(..))
                && !roots.iter().any(|(root, _)| *root == path)
            {
                let below = one
                    .files
                    .iter()
                    .filter_map(|(there, node)| Some((there.strip_prefix(&path)?.strip_prefix('/')?, node)));
                entries.extend(below.map(|(rest, node)| (format!("{last}/{rest}"), node.clone())));
            }
            return Ok(Reply {
                status: 200,
                headers: vec![
                    ("Content-Type", "application/x-tar".into()),
                    ("X-Docker-Container-Path-Stat", BASE64_STANDARD.encode(stat.to_string())),
                ],
                body: packed(&entries, changed),
            });
        }
        if !matches!(found, Node::Folder(..)) {
            return Err(no(400, "extraction point is not a directory"));
        }
        let user = one.config["User"].as_str().unwrap_or_default();
        let to_user = request.text("copyUIDGID") == "true" && !user.is_empty();
        let user = if to_user { Some(ids_of(user, &one.files)?) } else { None };
        // The numbers of the user are not mapped, although they should be.
        let owner_of = |head: &tar::Header| match user {
            Some(user) => Ok(user),
            None => {
                let ids = (head.uid().unwrap(), head.gid().unwrap());
                match [ids.0, ids.1].into_iter().find(|id| self.first_id > 0 && *id >= 1 << 16) {
                    Some(id) => Err(no(500, format!("container ID {id} cannot be mapped to a host ID"))),
                    None => Ok((self.first_id + ids.0, self.first_id + ids.1)),
                }
            }
        };
        let mut changes = Vec::new();
        let mut archive = tar::Archive::new(request.body.as_slice());
        for entry in archive.entries().map_err(|error| no(500, error))? {
            let mut entry = entry.map_err(|_| no(500, "unexpected EOF"))?;
            let path = entry.path().unwrap().to_string_lossy().into_owned();
            let node = match entry.header().entry_type() {
                tar::EntryType::Directory => {
                    let (user, group) = owner_of(entry.header())?;
                    Node::Folder(user, group)
                }
                tar::EntryType::Symlink => {
                    Node::Link(entry.link_name().unwrap().unwrap().to_string_lossy().into_owned())
                }
                _ => {
                    let mut text = String::new();
                    std::io::Read::read_to_string(&mut entry, &mut text).map_err(|error| no(500, error))?;
                    Node::File(text)
                }
            };
            let changed = entry.header().mtime().unwrap();
            changes.push((path.trim_start_matches("./").trim_end_matches('/').to_owned(), node, changed));
        }
        for (below, node, changed) in changes {
            // The folder that is unpacked into stays as it is.
            if below.is_empty() || below == "." {
                continue;
            }
            let place = format!("{}/{below}", path.trim_end_matches('/'));
            match (roots.iter().find(|(root, _)| *root == place), node) {
                (Some((_, volume)), Node::Folder(user, group)) => {
                    let volume = self.volumes.get_mut(volume).unwrap();
                    (volume.owner, volume.changed) = ((user, group), changed);
                }
                (Some(_), _) => return Err(no(500, "the fake engine puts nothing over a volume")),
                // A folder takes the place of a link, which is why the owner of a
                // volume behind a link cannot be set at the link.
                (None, node) => {
                    self.containers[at].files.insert(place, node);
                }
            }
        }
        Ok(done(200))
    }
}

fn folders_above(files: &mut BTreeMap<String, Node>, path: &str, owner: u64) {
    for (end, _) in path.match_indices('/').skip(1) {
        files.entry(path[..end].to_owned()).or_insert(Node::Folder(owner, owner));
    }
}
/// User and group of `USER`, by the passwd and group files of the image. A
/// number needs no line there; without one its group is 0.
fn ids_of(user: &str, files: &BTreeMap<String, Node>) -> Result<(u64, u64), Reply> {
    let lines = |path: &str| match files.get(path) {
        Some(Node::File(text)) => {
            text.lines().map(|line| line.split(':').map(str::to_owned).collect::<Vec<_>>()).collect()
        }
        _ => Vec::new(),
    };
    let number = |line: &[String], at: usize| line[at].parse::<u64>().unwrap();
    let (name, group) = user.split_once(':').unwrap_or((user, ""));
    let users = lines("/etc/passwd");
    let known = match name.parse::<u64>() {
        Ok(id) => users.iter().find(|line| number(line, 2) == id).map_or((id, 0), |line| (id, number(line, 3))),
        Err(_) => {
            let line = users.iter().find(|line| line[0] == name).ok_or_else(|| {
                let why = "no matching entries in passwd file";
                no(400, format!("failed to look up user \"{name}\" in container: {why}"))
            })?;
            (number(line, 2), number(line, 3))
        }
    };
    if group.is_empty() {
        return Ok(known);
    }
    let id = group.parse::<u64>().ok();
    let id = id.or_else(|| lines("/etc/group").iter().find(|line| line[0] == group).map(|line| number(line, 2)));
    let id = id.ok_or_else(|| {
        let why = "no matching entries in group file";
        no(400, format!("failed to look up group \"{group}\" in container: {why}"))
    })?;
    Ok((known.0, id))
}
/// The path without links, the last part only with `follow`. What is not there
/// stays as it is.
fn resolved(files: &BTreeMap<String, Node>, path: &str, follow: bool) -> Result<String, Reply> {
    let mut left: Vec<String> = path.split('/').rev().filter(|part| !part.is_empty()).map(str::to_owned).collect();
    let (mut done, mut links) = (String::new(), 0);
    while let Some(part) = left.pop() {
        if part == "." || part == ".." {
            done.truncate(if part == "." { done.len() } else { done.rfind('/').unwrap_or(0) });
            continue;
        }
        let next = format!("{done}/{part}");
        match files.get(&next) {
            Some(Node::Link(target)) if follow || !left.is_empty() => {
                links += 1;
                if links > 255 {
                    return Err(no(500, format!("too many links in {path}")));
                }
                if target.starts_with('/') {
                    done.clear();
                }
                left.extend(target.split('/').rev().filter(|part| !part.is_empty()).map(str::to_owned));
            }
            _ => done = next,
        }
    }
    Ok(if done.is_empty() { "/".into() } else { done })
}
fn packed(entries: &[(String, Node)], changed: u64) -> Vec<u8> {
    let mut tar = tar::Builder::new(Vec::new());
    for (name, node) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_mtime(changed);
        header.set_size(0);
        header.set_uid(0);
        header.set_gid(0);
        match node {
            Node::Folder(user, group) => {
                header.set_uid(*user);
                header.set_gid(*group);
                header.set_entry_type(tar::EntryType::Directory);
                tar.append_data(&mut header, format!("{name}/"), &[][..]).unwrap();
            }
            Node::Link(target) => {
                header.set_entry_type(tar::EntryType::Symlink);
                tar.append_link(&mut header, name, target).unwrap();
            }
            Node::File(text) => {
                header.set_size(text.len() as u64);
                tar.append_data(&mut header, name, text.as_bytes()).unwrap();
            }
        }
    }
    tar.into_inner().unwrap()
}
