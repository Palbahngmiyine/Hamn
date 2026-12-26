//! Everything that flows for one run of a service: its two helpers, the
//! connections of clients, and those that the service opens to `connects`.
//!
//! Each helper has a task that reads and writes its stream, and each connection
//! one that moves its bytes. They share `State` behind a lock that is never held
//! while anything waits, so the task of a helper waits for no client and for
//! nobody else: what a client does not take stays in the queue of its own
//! connection, which the window of PROTOCOL.md bounds.
//!
//! At most 200 connections, both directions together, those that wait for an
//! answer too; 64 to one target.
use super::{
    clock,
    conn::{Conn, Reading, Writing},
    engine::Attached,
    listener::Incoming,
    mesh::{self, Asked, Mesh},
    mux::{self, Broken, DATA_MAX, Mux, Refusal},
    spec::Protocol,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    io,
    pin::pin,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{Notify, oneshot},
    time::{Instant, sleep, timeout},
};
use tokio_util::{
    sync::CancellationToken,
    task::{TaskTracker, task_tracker::TaskTrackerToken},
};

const PLACES: usize = 200;
const TARGET_PLACES: usize = 64;
/// For the answer of the inner helper to one OPEN.
const OPENING: Duration = Duration::from_secs(10);
/// What is left of a connection after one side is gone.
const LINGER: Duration = Duration::from_secs(5);
/// For a client that is refused only because of others or of a run's end.
const RETRY_SOON_MS: u64 = 1000;
const PORTS: Duration = Duration::from_secs(2);
/// For a helper to end after its input.
const HELPER_END: Duration = Duration::from_secs(1);
const LOG_PAUSE: Duration = Duration::from_secs(10);
/// What is read from a client at once, in a buffer of each connection.
const PIECE: usize = 16384;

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
    shared: Arc<Shared>,
}
/// With the names that macOS has in `vm status`. `open`: those of clients and
/// other services to this one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Counts {
    pub open: usize,
    pub from: Vec<(String, usize)>,
    pub targets: Vec<Target>,
    /// 0: no byte has moved in this run.
    pub last_activity_ms: i64,
}
/// `open`: answered ones. `total` and `failed` since the start of this run; one
/// that the service gave up itself is in `total` only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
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

struct Shared {
    settings: Settings,
    state: Mutex<State>,
    connections: TaskTracker,
    helpers: TaskTracker,
    /// The service has ended: nothing new, and nothing waits for it any more.
    /// Cancelled under the lock.
    ending: CancellationToken,
    /// Every connection is reset now.
    cut: CancellationToken,
    /// The helpers are let go.
    quit: CancellationToken,
    /// A number was closed by what a helper's task has written.
    closed: Notify,
}
struct State {
    report: Box<dyn Fn(Event) + Send>,
    /// `Broken` was reported.
    broken: bool,
    inner: Side,
    outer: Side,
    /// Connections, both directions together, and those of `forward`.
    places: usize,
    incoming: usize,
    from: BTreeMap<String, usize>,
    /// In the order of `Settings::targets`.
    targets: Vec<(Target, Gate)>,
    last_activity_ms: i64,
}
/// Keeps a service that asks again and again from filling the log.
#[derive(Default)]
struct Gate {
    until: Option<Instant>,
    left_out: u64,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
    Inner,
    Outer,
}
/// One helper.
struct Side {
    mux: Mux,
    lines: HashMap<u32, Entry>,
    /// `mux.next()` may have something, or `closing` was set.
    due: Arc<Notify>,
    attached: bool,
    /// It ended or broke the protocol.
    lost: bool,
    closing: bool,
    ready: Option<oneshot::Sender<Result<(), String>>>,
    ports: Vec<oneshot::Sender<Vec<u16>>>,
}
/// What a helper has said about one number and its connection has not taken yet.
struct Entry {
    data: VecDeque<u8>,
    ended: bool,
    answer: Option<Result<(), Refusal>>,
    signals: Arc<Signals>,
}
enum News {
    Answer(Result<(), Refusal>),
    Data(Vec<u8>),
    End,
    Reset,
    Room,
}
#[derive(Default)]
struct Signals {
    /// Something for `Line::next` or `Line::answer`.
    news: Notify,
    room: Notify,
    /// The helper has reset the connection or is lost.
    cut: CancellationToken,
}

impl Relay {
    /// `report` returns at once and calls nothing here: it may be called while
    /// the lock of the relay is held. The relay never waits for the driver.
    pub fn new(settings: Settings, report: impl Fn(Event) + Send + 'static) -> Self {
        let side = |mux| Side {
            mux,
            lines: HashMap::new(),
            due: Arc::default(),
            attached: false,
            lost: false,
            closing: false,
            ready: None,
            ports: Vec::new(),
        };
        let target = |name: &String| (Target { name: name.clone(), ..Target::default() }, Gate::default());
        let state = State {
            report: Box::new(report),
            broken: false,
            inner: side(Mux::inner()),
            outer: side(Mux::outer(settings.targets.clone())),
            places: 0,
            incoming: 0,
            from: BTreeMap::new(),
            targets: settings.targets.iter().map(target).collect(),
            last_activity_ms: 0,
        };
        Self {
            shared: Arc::new(Shared {
                settings,
                state: Mutex::new(state),
                connections: TaskTracker::new(),
                helpers: TaskTracker::new(),
                ending: CancellationToken::new(),
                cut: CancellationToken::new(),
                quit: CancellationToken::new(),
                closed: Notify::new(),
            }),
        }
    }
    /// Before the helper is started. The answer comes with its READY; a helper
    /// that ends before it is told here and not as `Broken`.
    pub fn outer(&self, attached: Attached) -> oneshot::Receiver<Result<(), String>> {
        let (ready, answer) = oneshot::channel();
        self.attach(Which::Outer, attached, Some(ready));
        answer
    }
    pub fn inner(&self, attached: Attached) {
        self.attach(Which::Inner, attached, None);
    }
    fn attach(&self, which: Which, attached: Attached, ready: Option<oneshot::Sender<Result<(), String>>>) {
        let mut state = self.shared.lock();
        if self.shared.ending.is_cancelled() {
            return;
        }
        let side = state.side(which);
        (side.attached, side.ready) = (true, ready);
        let serve = self.shared.helpers.track_future(self.shared.clone().serve(which, attached));
        drop(state);
        tokio::spawn(serve);
    }
    /// Takes over an accepted connection. Reports `Closed` once, also when the
    /// limit or the service refuses it.
    pub fn forward(&self, incoming: Incoming) {
        let shared = &self.shared;
        let mut state = shared.lock();
        let ending = shared.ending.is_cancelled();
        if ending || state.places >= PLACES {
            (state.report)(Event::Closed);
            drop(state);
            let why = if ending { Refusal::Failed } else { Refusal::Busy };
            tokio::spawn(shared.clone().refuse(incoming, why));
            return;
        }
        state.places += 1;
        state.incoming += 1;
        let place = Place { shared: shared.clone(), _tracked: shared.connections.token(), from: None, outgoing: false };
        drop(state);
        tokio::spawn(incoming_connection(incoming, place));
    }
    /// Stops the attempts of the inner helper; within 2 s, else empty.
    pub async fn ports(&self) -> Vec<u16> {
        let (sender, answer) = oneshot::channel();
        {
            let mut state = self.shared.lock();
            if !state.inner.attached || state.inner.lost {
                return Vec::new();
            }
            state.inner.mux.ask_ports();
            state.inner.ports.push(sender);
            state.inner.due.notify_one();
        }
        timeout(PORTS, answer).await.map(Result::unwrap_or_default).unwrap_or_default()
    }
    /// The service has ended: delivers what clients still have to read for at
    /// most `limit`, then resets the rest and ends the helpers' input. Safe to
    /// drop, also without either helper; a `cancel` may follow.
    pub async fn finish(&self, limit: Duration) {
        let shared = &self.shared;
        shared.stop_beginning();
        let _ = timeout(limit, shared.connections.wait()).await;
        shared.cut.cancel();
        shared.connections.wait().await;
        for side in [Which::Inner, Which::Outer] {
            let mut state = shared.lock();
            state.side(side).closing = true;
            state.side(side).due.notify_one();
        }
        let _ = timeout(HELPER_END, shared.helpers.wait()).await;
        shared.quit.cancel();
        shared.helpers.wait().await;
    }
    /// Now, with resets, waiting for nobody. As `finish`, it reports the end of
    /// every connection and of every wait for a target before it returns, and
    /// nothing afterwards but `Closed` for a `forward` that still comes.
    /// Repeatable.
    pub async fn cancel(&self) {
        let shared = &self.shared;
        shared.stop_beginning();
        shared.cut.cancel();
        shared.quit.cancel();
        shared.connections.wait().await;
        shared.helpers.wait().await;
    }
    pub async fn counts(&self) -> Counts {
        let state = self.shared.lock();
        Counts {
            open: state.incoming,
            from: state.from.iter().map(|(name, count)| (name.clone(), *count)).collect(),
            targets: state.targets.iter().map(|(target, _)| target.clone()).collect(),
            last_activity_ms: state.last_activity_ms,
        }
    }
}
impl Drop for Relay {
    fn drop(&mut self) {
        self.shared.lock().report = Box::new(|_| {});
        self.shared.stop_beginning();
        self.shared.cut.cancel();
        self.shared.quit.cancel();
    }
}

impl State {
    fn side(&mut self, which: Which) -> &mut Side {
        match which {
            Which::Inner => &mut self.inner,
            Which::Outer => &mut self.outer,
        }
    }
    /// Everything but OPEN.
    fn happened(&mut self, which: Which, event: mux::Event) {
        let (id, news) = match event {
            mux::Event::Ready => {
                match self.side(which).ready.take() {
                    Some(ready) => drop(ready.send(Ok(()))),
                    None => (self.report)(Event::Ready),
                }
                return;
            }
            mux::Event::Ports(ports) => {
                for sender in self.side(which).ports.drain(..) {
                    let _ = sender.send(ports.clone());
                }
                return;
            }
            mux::Event::Open { .. } => unreachable!("it needs a task"),
            mux::Event::Opened(id) => (id, News::Answer(Ok(()))),
            mux::Event::Refused(id, why) => (id, News::Answer(Err(why))),
            mux::Event::Data(id, bytes) => (id, News::Data(bytes)),
            mux::Event::End(id) => (id, News::End),
            mux::Event::Reset(id) => (id, News::Reset),
            mux::Event::Room(id) => (id, News::Room),
        };
        if let Some(entry) = self.side(which).lines.get_mut(&id) {
            match news {
                News::Answer(answer) => entry.answer = Some(answer),
                News::Data(bytes) => entry.data.extend(&bytes),
                News::End => entry.ended = true,
                News::Reset => entry.signals.cut.cancel(),
                News::Room => return entry.signals.room.notify_one(),
            }
            entry.signals.news.notify_one();
        }
    }
    fn refused(&mut self, target: usize, why: Refusal) {
        let (target, gate) = &mut self.targets[target];
        target.failed += 1;
        target.last_failure = Some(why.word().into());
        let now = Instant::now();
        if gate.until.is_some_and(|until| now < until) {
            gate.left_out += 1;
            return;
        }
        let more = match std::mem::take(&mut gate.left_out) {
            0 => String::new(),
            count => format!(" (and {count} more not logged)"),
        };
        gate.until = Some(now + LOG_PAUSE);
        eprintln!("hamn: a connection to service {} failed: {}{more}", target.name, why.word());
    }
}
impl Side {
    fn begin(&mut self, id: u32) -> Arc<Signals> {
        let signals = Arc::<Signals>::default();
        self.lines
            .insert(id, Entry { data: VecDeque::new(), ended: false, answer: None, signals: signals.clone() });
        signals
    }
}
impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }
    fn stop_beginning(&self) {
        let _state = self.lock();
        self.ending.cancel();
        self.connections.close();
        self.helpers.close();
    }
    /// Apart from its connection, which is over already.
    async fn refuse(self: Arc<Self>, incoming: Incoming, why: Refusal) {
        match incoming {
            Incoming::Client(conn) => conn.refuse(self.settings.protocol, why, RETRY_SOON_MS).await,
            Incoming::Service(stream) => {
                let settings = &self.settings;
                if let Some(asked) = mesh::asked(settings.mesh.store(), &settings.name, stream).await {
                    asked.refuse(why).await;
                }
            }
        }
    }

    /// The task of one helper.
    async fn serve(self: Arc<Self>, which: Which, attached: Attached) {
        let Attached { mut output, errors, mut input } = attached;
        let due = self.lock().side(which).due.clone();
        let write = async {
            loop {
                let (bytes, closing) = {
                    let mut state = self.lock();
                    let side = state.side(which);
                    (side.mux.next(), side.closing)
                };
                if !bytes.is_empty() {
                    self.closed.notify_waiters();
                    input.write_all(&bytes).await?;
                    input.flush().await?;
                } else if closing {
                    return input.shutdown().await;
                } else {
                    due.notified().await;
                }
            }
        };
        let read = async {
            let mut buffer = vec![0; DATA_MAX];
            loop {
                // Its last words came before, in the same stream.
                let count = match output.read(&mut buffer).await {
                    Ok(0) => return format!("the connection helper has ended: {}", errors.borrow().trim()),
                    Ok(count) => count,
                    Err(error) => {
                        return format!("the stream of the connection helper broke: {error}: {}", errors.borrow().trim());
                    }
                };
                if let Err(Broken(why)) = self.receive(which, &buffer[..count]) {
                    return format!("the connection helper broke the protocol: {why}");
                }
            }
        };
        let work = async {
            let mut read = pin!(read);
            tokio::select! {
                why = &mut read => why,
                // One that has ended says so on its output too.
                written = write => match (timeout(HELPER_END, &mut read).await, written) {
                    (Ok(why), _) => why,
                    (Err(_), Err(error)) => format!("the connection helper takes no input: {error}"),
                    (Err(_), Ok(())) => "the connection helper does not end".into(),
                },
            }
        };
        tokio::select! {
            () = self.quit.cancelled() => {}
            why = work => self.lose(which, why.trim_end_matches([':', ' ']).to_owned()),
        }
    }
    fn receive(self: &Arc<Self>, which: Which, bytes: &[u8]) -> Result<(), Broken> {
        let (mut events, mut requests) = (Vec::new(), Vec::new());
        let mut state = self.lock();
        let result = state.side(which).mux.receive(bytes, &mut events);
        for event in events {
            match event {
                mux::Event::Open { id, target } => requests.extend(self.requested(&mut state, id, target)),
                event => state.happened(which, event),
            }
        }
        // An answer, or a CREDIT that lets waiting bytes go.
        state.side(which).due.notify_one();
        drop(state);
        for request in requests {
            tokio::spawn(outgoing_connection(request));
        }
        result
    }
    /// The service asks for a connection to one of `connects`.
    fn requested(self: &Arc<Self>, state: &mut State, id: u32, target: usize) -> Option<Request> {
        let used = &mut state.targets[target].0;
        used.total += 1;
        if state.places >= PLACES || used.open + used.waiting >= TARGET_PLACES || self.ending.is_cancelled() {
            state.outer.mux.answer(id, Some(Refusal::Busy));
            state.refused(target, Refusal::Busy);
            return None;
        }
        used.waiting += 1;
        state.places += 1;
        (state.report)(Event::TargetWaitBegin);
        let signals = state.outer.begin(id);
        Some(Request {
            used: Used { shared: self.clone(), target, waits: true, open: false },
            line: Line { shared: self.clone(), which: Which::Outer, id, target: Some(target), signals },
            place: Place { shared: self.clone(), _tracked: self.connections.token(), from: None, outgoing: true },
        })
    }
    /// The helper is gone, and with it all that it had open.
    fn lose(&self, which: Which, why: String) {
        let mut state = self.lock();
        let side = state.side(which);
        side.lost = true;
        side.ports.clear();
        for entry in side.lines.values_mut() {
            entry.answer.get_or_insert(Err(Refusal::Failed));
            entry.signals.cut.cancel();
            entry.signals.news.notify_one();
        }
        self.closed.notify_waiters();
        if let Some(ready) = side.ready.take() {
            let _ = ready.send(Err(why));
        } else if !self.ending.is_cancelled() && !std::mem::replace(&mut state.broken, true) {
            (state.report)(Event::Broken(why));
        }
    }
}

/// One of the 200, until it is dropped, and what `finish` and `cancel` wait for.
struct Place {
    shared: Arc<Shared>,
    /// After the report: fields are dropped after `drop`.
    _tracked: TaskTrackerToken,
    from: Option<String>,
    outgoing: bool,
}
impl Place {
    fn of_service(&mut self, name: &str) {
        *self.shared.lock().from.entry(name.into()).or_default() += 1;
        self.from = Some(name.into());
    }
}
impl Drop for Place {
    fn drop(&mut self) {
        let mut state = self.shared.lock();
        state.places -= 1;
        if let Some(name) = self.from.take()
            && let Some(count) = state.from.get_mut(&name)
        {
            *count -= 1;
            if *count == 0 {
                state.from.remove(&name);
            }
        }
        if !self.outgoing {
            state.incoming -= 1;
            (state.report)(Event::Closed);
        }
    }
}
/// One of the 64 to a target, until it is dropped. It waits first.
struct Used {
    shared: Arc<Shared>,
    target: usize,
    waits: bool,
    open: bool,
}
impl Used {
    /// The wait is over. Under the lock of the caller, so that nobody finds the
    /// connection in neither count.
    fn answered(&mut self, state: &mut State, open: bool) {
        (self.waits, self.open) = (false, open);
        let target = &mut state.targets[self.target].0;
        target.waiting -= 1;
        target.open += usize::from(open);
        (state.report)(Event::TargetWaitEnd);
    }
}
impl Drop for Used {
    fn drop(&mut self) {
        let shared = self.shared.clone();
        let mut state = shared.lock();
        if self.waits {
            self.answered(&mut state, false);
        } else if self.open {
            state.targets[self.target].0.open -= 1;
        }
    }
}
/// Of the service, which has no answer yet. In the order in which it is dropped:
/// the place is given back last.
struct Request {
    used: Used,
    line: Line,
    place: Place,
}
/// One number of a helper. Dropped before both ends: a reset.
struct Line {
    shared: Arc<Shared>,
    which: Which,
    id: u32,
    target: Option<usize>,
    signals: Arc<Signals>,
}
enum Piece {
    Data(Vec<u8>),
    End,
    Reset,
}
impl Line {
    /// Asks the inner helper for the port of the service. `None`: it is lost, or
    /// its numbers are used up.
    fn open(shared: &Arc<Shared>) -> Option<Self> {
        let mut state = shared.lock();
        let side = &mut state.inner;
        let id = if side.lost { None } else { side.mux.open() }?;
        side.due.notify_one();
        Some(Self { shared: shared.clone(), which: Which::Inner, id, target: None, signals: side.begin(id) })
    }
    fn with<T>(&self, act: impl FnOnce(&mut Side) -> T) -> T {
        let mut state = self.shared.lock();
        let side = state.side(self.which);
        side.due.notify_one();
        act(side)
    }
    fn entry<T>(&self, look: impl FnOnce(&mut Entry) -> T) -> T {
        let mut state = self.shared.lock();
        look(state.side(self.which).lines.get_mut(&self.id).expect("there until the line is dropped"))
    }
    /// Whether the service took the connection.
    async fn answer(&self) -> Result<(), Refusal> {
        loop {
            if let Some(answer) = self.entry(|entry| entry.answer) {
                return answer;
            }
            self.signals.news.notified().await;
        }
    }
    /// Data that came before an end or a reset is given first.
    async fn next(&self) -> Piece {
        loop {
            let piece = self.entry(|entry| {
                if !entry.data.is_empty() {
                    let count = entry.data.len().min(DATA_MAX);
                    let (front, back) = entry.data.as_slices();
                    let front = &front[..count.min(front.len())];
                    let piece = [front, &back[..count - front.len()]].concat();
                    entry.data.drain(..count);
                    // A quiet connection keeps no memory.
                    if entry.data.is_empty() {
                        entry.data = VecDeque::new();
                    }
                    return Some(Piece::Data(piece));
                }
                if entry.signals.cut.is_cancelled() {
                    return Some(Piece::Reset);
                }
                entry.ended.then_some(Piece::End)
            });
            match piece {
                Some(piece) => return piece,
                None => self.signals.news.notified().await,
            }
        }
    }
    fn consumed(&self, count: usize) {
        self.with(|side| side.mux.consumed(self.id, count));
        self.moved();
    }
    fn send(&self, bytes: &[u8]) -> usize {
        self.moved();
        self.with(|side| side.mux.send(self.id, bytes))
    }
    fn moved(&self) {
        let now = clock::wall_ms();
        let mut state = self.shared.lock();
        match self.target {
            Some(target) => state.targets[target].0.last_activity_ms = Some(now),
            None => state.last_activity_ms = now,
        }
    }
    fn end(&self) {
        self.with(|side| side.mux.end(self.id));
    }
    /// Until the helper was told of both ends, or the run ends. Until then it has
    /// its place. Whether the service has reset it before.
    async fn closed(&self) -> bool {
        loop {
            let mut closed = pin!(self.shared.closed.notified());
            closed.as_mut().enable();
            if self.signals.cut.is_cancelled() {
                return true;
            }
            if !self.with(|side| side.mux.is_open(self.id)) {
                return false;
            }
            tokio::select! {
                () = closed => {}
                () = self.signals.cut.cancelled() => {}
                () = self.shared.ending.cancelled() => return false,
            }
        }
    }
}
impl Drop for Line {
    fn drop(&mut self) {
        self.with(|side| {
            side.lines.remove(&self.id);
            side.mux.reset(self.id);
        });
    }
}

async fn incoming_connection(incoming: Incoming, mut place: Place) {
    enum Client {
        Address(Conn),
        Service(Asked),
    }
    let shared = place.shared.clone();
    let settings = &shared.settings;
    let mut client = match incoming {
        Incoming::Client(conn) => Client::Address(conn),
        Incoming::Service(stream) => {
            let asked = tokio::select! {
                asked = mesh::asked(settings.mesh.store(), &settings.name, stream) => asked,
                () = shared.ending.cancelled() => None,
            };
            let Some(asked) = asked else { return };
            place.of_service(&asked.from);
            Client::Service(asked)
        }
    };
    let line = Line::open(&shared);
    let gone = async {
        match &mut client {
            Client::Address(conn) => conn.gone().await,
            Client::Service(_) => std::future::pending().await,
        }
    };
    let answer = async {
        match &line {
            Some(line) => timeout(OPENING, line.answer()).await.unwrap_or(Err(Refusal::Failed)),
            None => Err(Refusal::Failed),
        }
    };
    let opened = tokio::select! {
        () = gone => return,
        answer = answer => answer,
        () = shared.ending.cancelled() => Err(Refusal::Failed),
    };
    let why = opened.err().unwrap_or(Refusal::Failed);
    let (line, client) = match (line, client) {
        (Some(line), client) if opened.is_ok() => (line, client),
        (_, Client::Address(conn)) => {
            tokio::spawn(conn.refuse(settings.protocol, why, RETRY_SOON_MS));
            return;
        }
        (_, Client::Service(asked)) => {
            tokio::spawn(asked.refuse(why));
            return;
        }
    };
    let conn = match client {
        Client::Address(conn) => conn,
        Client::Service(asked) => match asked.accept().await {
            Ok(conn) => conn,
            Err(_) => return,
        },
    };
    connect(&line, conn).await;
}
async fn outgoing_connection(request: Request) {
    let Request { place: _place, line, mut used } = request;
    let target = used.target;
    let shared = line.shared.clone();
    let settings = &shared.settings;
    let dialed = tokio::select! {
        biased;
        // The service gave it up, or there is none any more.
        () = line.signals.cut.cancelled() => return,
        () = shared.ending.cancelled() => return,
        dialed = settings.mesh.dial(&settings.name, &settings.targets[target]) => dialed,
    };
    let conn = {
        let mut state = shared.lock();
        used.answered(&mut state, dialed.is_ok());
        state.outer.mux.answer(line.id, dialed.as_ref().err().copied());
        state.outer.due.notify_one();
        match dialed {
            Ok(conn) => conn,
            Err(why) => return state.refused(target, why),
        }
    };
    connect(&line, conn).await;
}

/// Moves the bytes of a connection that both sides have accepted, until it is
/// over for both or cut. Each direction ends by itself. Whatever goes wrong
/// resets what is left: by dropping `conn` and by whoever drops `line`.
async fn connect(line: &Line, conn: Conn) {
    tokio::select! {
        biased;
        () = line.shared.cut.cancelled() => {}
        () = flow(line, conn) => {}
    }
}
async fn flow(line: &Line, conn: Conn) {
    let (mut reading, mut writing) = conn.split();
    // The client has ended its output; it takes no more input.
    let (ended, deaf) = (CancellationToken::new(), CancellationToken::new());
    let mut up = pin!(to_service(line, &mut reading, &ended, &deaf));
    let overdue = async {
        deaf.cancelled().await;
        ended.cancelled().await;
        sleep(LINGER).await;
    };
    let mut overdue = pin!(overdue);
    let reset_overdue = async {
        line.signals.cut.cancelled().await;
        sleep(LINGER).await;
    };
    let result = tokio::select! {
        biased;
        () = &mut up => return,
        result = to_client(line, &mut writing, &ended, &deaf) => result,
        () = &mut overdue => return,
        () = reset_overdue => return,
    };
    match result {
        Delivered::All => {}
        Delivered::UntilReset => {
            let _ = timeout(LINGER, writing.arrived()).await;
            return;
        }
        Delivered::ClientReset => return,
    }
    // The service said everything. The client may go on.
    let was_reset = tokio::select! {
        biased;
        () = &mut up => false,
        () = ended.cancelled() => line.closed().await,
        () = line.signals.cut.cancelled() => true,
        () = line.shared.ending.cancelled() => { writing.arrived().await; false }
        () = async { deaf.cancelled().await; sleep(LINGER).await } => false,
    };
    if was_reset {
        let _ = timeout(LINGER, writing.arrived()).await;
        writing.reset();
    }
}

/// Ends when the client has reset the connection. A client that is gone after
/// its end only takes no more.
async fn to_service(line: &Line, reading: &mut Reading, ended: &CancellationToken, deaf: &CancellationToken) {
    let mut buffer = vec![0; PIECE];
    loop {
        let count = match reading.read(&mut buffer).await {
            Err(_) => return,
            Ok(0) => break,
            Ok(count) => count,
        };
        let mut rest = &buffer[..count];
        while !rest.is_empty() {
            let taken = line.send(rest);
            rest = &rest[taken..];
            if taken > 0 {
                continue;
            }
            // Nothing is read meanwhile, and a client that is gone would keep
            // its place for as long as the service takes nothing.
            tokio::select! {
                () = line.signals.room.notified() => {}
                () = reading.gone() => if timeout(LINGER, line.signals.room.notified()).await.is_err() { return },
            }
        }
    }
    drop(buffer);
    line.end();
    ended.cancel();
    reading.gone().await;
    deaf.cancel();
    std::future::pending().await
}

enum Delivered {
    /// To its end, or dropped because the client takes no more.
    All,
    UntilReset,
    ClientReset,
}
async fn to_client(
    line: &Line,
    writing: &mut Writing,
    ended: &CancellationToken,
    deaf: &CancellationToken,
) -> Delivered {
    loop {
        match line.next().await {
            Piece::Data(bytes) => {
                if !deaf.is_cancelled()
                    && let Err(error) = writing.write(&bytes).await
                {
                    // Linux tells a reset once: here, and then an end to the
                    // reader, which would pass for a whole request.
                    if error.kind() == io::ErrorKind::ConnectionReset && !ended.is_cancelled() {
                        return Delivered::ClientReset;
                    }
                    deaf.cancel();
                }
                line.consumed(bytes.len());
            }
            Piece::End => {
                if !deaf.is_cancelled() && writing.end().await.is_err() {
                    deaf.cancel();
                }
                return Delivered::All;
            }
            Piece::Reset => return Delivered::UntilReset,
        }
    }
}

#[cfg(test)]
#[path = "relay_tests.rs"]
mod tests;
