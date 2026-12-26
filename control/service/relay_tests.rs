use super::*;
use crate::service::{
    conn::Stream,
    engine::Engine,
    mesh::Queues,
    store::{Store, TestHome},
    transport::small,
};
use tokio::{
    io::{DuplexStream, duplex},
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
};

/// Longer than anything here takes, and an end for what hangs.
const PATIENCE: Duration = Duration::from_secs(20);

const DATA: u8 = 1;
const CREDIT: u8 = 2;
const END: u8 = 3;
const RESET: u8 = 4;
const OPEN: u8 = 5;
const OPENED: u8 = 6;
const REFUSED: u8 = 7;
const READY: u8 = 8;
const ASK: u8 = 9;

/// A helper by hand, from PROTOCOL.md 3.
struct Helper {
    output: Option<DuplexStream>,
    input: DuplexStream,
    /// There to the end, as in `Engine::attach`: the reader of the output has it.
    errors: watch::Sender<String>,
}
impl Helper {
    /// `room`: of the pipe, each way.
    fn new(room: usize) -> (Self, Attached) {
        let ((output, theirs), (input, theirs_too)) = (duplex(room), duplex(room));
        let (sender, errors) = watch::channel(String::new());
        let attached = Attached { output: Box::pin(theirs), errors, input: Box::pin(theirs_too) };
        (Self { output: Some(output), input, errors: sender }, attached)
    }
    async fn say(&mut self, kind: u8, id: u32, content: &[u8]) {
        let mut frame = (content.len() as u32).to_be_bytes().to_vec();
        frame[0] = kind;
        frame.extend(id.to_be_bytes());
        frame.extend(content);
        self.output.as_mut().unwrap().write_all(&frame).await.unwrap();
    }
    async fn read(&mut self) -> Option<(u8, u32, Vec<u8>)> {
        let mut header = [0; 8];
        timeout(PATIENCE, self.input.read_exact(&mut header)).await.expect("a frame").ok()?;
        let mut content = vec![0; u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize];
        self.input.read_exact(&mut content).await.unwrap();
        Some((header[0], u32::from_be_bytes(header[4..].try_into().unwrap()), content))
    }
    async fn expect(&mut self, kind: u8, id: u32, content: &[u8]) {
        assert_eq!(self.read().await.expect("a frame"), (kind, id, content.to_vec()));
    }
    /// Takes an OPEN.
    async fn open(&mut self, id: u32) {
        self.expect(OPEN, id, b"").await;
        self.say(OPENED, id, b"").await;
    }
}

struct Run {
    relay: Relay,
    events: mpsc::UnboundedReceiver<Event>,
    /// Where the listeners of the targets would be.
    targets: Vec<mpsc::Receiver<Box<dyn Stream>>>,
    _home: TestHome,
}
impl Run {
    /// Service `db`, which connects to `api` and `log`; `web` connects to it.
    fn new(label: &str, protocol: Protocol) -> Self {
        let home = TestHome::new(label);
        home.add("web", &format!("{}connects: [db]\n", TestHome::CONFIG));
        let names = ["api", "log"];
        let (mut queues, mut targets) = (Queues::new(), Vec::new());
        for name in names {
            let (sender, receiver) = mpsc::channel(PLACES);
            queues.insert(name.into(), sender);
            targets.push(receiver);
        }
        let store: Arc<Store> = home.store.clone();
        let settings = Settings {
            name: "db".into(),
            targets: names.map(String::from).to_vec(),
            protocol,
            mesh: Mesh::Channels(store, Arc::new(Mutex::new(queues))),
        };
        let (sender, events) = mpsc::unbounded_channel();
        let relay = Relay::new(settings, move |event| drop(sender.send(event)));
        Self { relay, events, targets, _home: home }
    }
    /// With an inner helper that is ready.
    async fn ready(label: &str, protocol: Protocol) -> (Self, Helper) {
        let mut run = Self::new(label, protocol);
        let (mut helper, attached) = Helper::new(1 << 20);
        run.relay.inner(attached);
        helper.say(READY, 0, b"").await;
        run.expect(Event::Ready).await;
        (run, helper)
    }
    async fn outer(&self) -> Helper {
        let (mut helper, attached) = Helper::new(1 << 20);
        let ready = self.relay.outer(attached);
        helper.say(READY, 0, b"").await;
        assert_eq!(timeout(PATIENCE, ready).await.unwrap().unwrap(), Ok(()));
        helper
    }
    async fn expect(&mut self, event: Event) {
        assert_eq!(timeout(PATIENCE, self.events.recv()).await.expect("an event").unwrap(), event);
    }
    /// What was reported and not looked at.
    fn told(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| self.events.try_recv().ok()).collect()
    }
    /// A client in memory. `tokio::time::pause` may be on.
    fn client(&self) -> (Reading, Writing) {
        let (ours, theirs) = duplex(1024);
        self.relay.forward(Incoming::Client(Conn::Link(Box::new(theirs))));
        Conn::Link(Box::new(ours)).split()
    }
    async fn tcp_client(&self) -> TcpStream {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        self.relay.forward(Incoming::Client(Conn::client(listener.accept().await.unwrap().0).unwrap()));
        client
    }
    /// The next connection to a target, whose line was read.
    async fn target(&mut self, index: usize) -> Box<dyn Stream> {
        let mut stream = timeout(PATIENCE, self.targets[index].recv()).await.expect("a connection").unwrap();
        let mut line = [0; 14];
        stream.read_exact(&mut line).await.unwrap();
        assert_eq!(&line, b"{\"from\":\"db\"}\n");
        stream
    }
    async fn settle(&self, done: impl Fn(&Counts) -> bool) {
        let start = Instant::now();
        loop {
            let counts = self.relay.counts().await;
            if done(&counts) {
                break;
            }
            assert!(start.elapsed() < PATIENCE, "{counts:?}");
            sleep(Duration::from_millis(5)).await;
        }
    }
    fn is_empty(&self) -> bool {
        let state = self.relay.shared.lock();
        state.places == 0 && state.inner.lines.is_empty() && state.outer.lines.is_empty() && state.from.is_empty()
    }
}
async fn accept(mut stream: Box<dyn Stream>) -> (Reading, Writing) {
    stream.write_all(b"{\"ok\":true}\n").await.unwrap();
    Conn::Link(stream).split()
}
async fn text(reading: &mut Reading) -> io::Result<String> {
    let (mut text, mut buffer) = (Vec::new(), vec![0; 4096]);
    loop {
        match timeout(PATIENCE, reading.read(&mut buffer)).await.expect("bytes or an end")? {
            0 => return Ok(String::from_utf8(text).unwrap()),
            count => text.extend(&buffer[..count]),
        }
    }
}
fn is_reset<T: std::fmt::Debug>(result: io::Result<T>) {
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
}

#[tokio::test]
async fn a_client_and_the_service_talk_and_each_ends_by_itself() {
    let (mut run, mut helper) = Run::ready("r-talk", Protocol::Tcp).await;
    // The client ends first, then the service; and the other way round.
    let (mut reading, mut writing) = run.client();
    helper.open(1).await;
    writing.write(b"question").await.unwrap();
    writing.end().await.unwrap();
    helper.expect(DATA, 1, b"question").await;
    helper.expect(END, 1, b"").await;
    helper.say(DATA, 1, b"answer").await;
    assert_eq!(run.told(), []);
    helper.say(END, 1, b"").await;
    assert_eq!(text(&mut reading).await.unwrap(), "answer");
    run.expect(Event::Closed).await;

    let (mut reading, mut writing) = run.client();
    helper.open(2).await;
    helper.say(DATA, 2, b"greeting").await;
    helper.say(END, 2, b"").await;
    assert_eq!(text(&mut reading).await.unwrap(), "greeting");
    writing.write(b"thanks").await.unwrap();
    helper.expect(DATA, 2, b"thanks").await;
    assert_eq!((run.told(), run.relay.counts().await.open), (vec![], 1));
    writing.end().await.unwrap();
    helper.expect(END, 2, b"").await;
    run.expect(Event::Closed).await;
    let counts = run.relay.counts().await;
    assert!(counts.last_activity_ms > 0);
    assert_eq!(counts.open, 0);
    assert!(run.is_empty());
}

#[tokio::test]
async fn a_reset_of_the_client_reaches_the_service() {
    let (mut run, mut helper) = Run::ready("r-crst", Protocol::Tcp).await;
    let client = run.tcp_client().await;
    helper.open(1).await;
    client.set_zero_linger().unwrap();
    drop(client);
    helper.expect(RESET, 1, b"").await;
    run.expect(Event::Closed).await;
    // While the service takes nothing, so that the client is not read.
    let mut client = run.tcp_client().await;
    helper.open(2).await;
    client.write_all(&[2; 100_000]).await.unwrap();
    let mut count = 0;
    while count < 65536 {
        let (kind, id, content) = helper.read().await.unwrap();
        assert_eq!((kind, id), (DATA, 2));
        count += content.len();
    }
    client.set_zero_linger().unwrap();
    drop(client);
    helper.expect(RESET, 2, b"").await;
    run.expect(Event::Closed).await;
    // Before the service has answered.
    let client = run.tcp_client().await;
    helper.expect(OPEN, 3, b"").await;
    client.set_zero_linger().unwrap();
    drop(client);
    helper.expect(RESET, 3, b"").await;
    run.expect(Event::Closed).await;
    assert!(run.is_empty());
}

#[tokio::test]
async fn a_client_that_is_gone_after_its_end_does_not_cut_what_it_sent() {
    let (mut run, mut helper) = Run::ready("r-gone", Protocol::Tcp).await;
    let mut client = run.tcp_client().await;
    helper.open(1).await;
    client.write_all(b"note").await.unwrap();
    // Closed in good order, and the answer makes its system reset it.
    drop(client);
    helper.expect(DATA, 1, b"note").await;
    helper.expect(END, 1, b"").await;
    for _ in 0..20 {
        helper.say(DATA, 1, &[0; 100]).await;
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(run.told(), []);
    helper.say(END, 1, b"").await;
    run.expect(Event::Closed).await;
    // Nothing about the connection was said since: not even a reset.
    run.relay.ports().await;
    helper.expect(ASK, 0, b"").await;
}

#[tokio::test(start_paused = true)]
async fn a_reset_of_the_service_comes_after_its_bytes() {
    let (mut run, mut helper) = Run::ready("r-srst", Protocol::Tcp).await;
    let (mut reading, _writing) = run.client();
    helper.open(1).await;
    helper.say(DATA, 1, &[b'x'; 5000]).await;
    helper.say(RESET, 1, b"").await;
    let mut buffer = [0; 5000];
    let mut count = 0;
    while count < 5000 {
        count += reading.read(&mut buffer).await.unwrap();
    }
    is_reset(reading.read(&mut buffer).await);
    run.expect(Event::Closed).await;

    // A client that does not read has 5 s.
    let (mut reading, _writing) = run.client();
    helper.open(2).await;
    helper.say(DATA, 2, &[b'x'; 5000]).await;
    helper.say(RESET, 2, b"").await;
    let start = Instant::now();
    run.expect(Event::Closed).await;
    assert_eq!(start.elapsed().as_secs(), 5);
    is_reset(text(&mut reading).await);
}

#[tokio::test(start_paused = true)]
async fn a_service_that_does_not_answer_has_10_seconds() {
    let (mut run, mut helper) = Run::ready("r-open", Protocol::Tcp).await;
    let (mut reading, _writing) = run.client();
    helper.expect(OPEN, 1, b"").await;
    let start = Instant::now();
    run.expect(Event::Closed).await;
    assert_eq!(start.elapsed().as_secs(), 10);
    helper.expect(RESET, 1, b"").await;
    is_reset(text(&mut reading).await);
    // The answer crosses the reset.
    helper.say(OPENED, 1, b"").await;
    let (mut reading, _writing) = run.client();
    helper.expect(OPEN, 2, b"").await;
    helper.say(REFUSED, 2, &[4]).await;
    run.expect(Event::Closed).await;
    is_reset(text(&mut reading).await);
    assert_eq!(run.told(), []);
}

#[tokio::test]
async fn a_refused_http_client_is_told_why() {
    let (mut run, mut helper) = Run::ready("r-http", Protocol::Http).await;
    let ask = async |client: &mut TcpStream| {
        client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut answer = String::new();
        timeout(PATIENCE, client.read_to_string(&mut answer)).await.unwrap().unwrap();
        assert!(answer.starts_with("HTTP/1.1 503 ") && answer.contains("\r\nRetry-After: 1\r\n"));
        answer.rsplit_once("\r\n\r\n").unwrap().1.to_owned()
    };
    let mut client = run.tcp_client().await;
    helper.expect(OPEN, 1, b"").await;
    helper.say(REFUSED, 1, &[4]).await;
    // The connection is over for the machine before the client has its answer.
    run.expect(Event::Closed).await;
    assert_eq!(ask(&mut client).await, "failed\n");

    // Its places can be taken by connections that are over here.
    let mut client = run.tcp_client().await;
    helper.expect(OPEN, 2, b"").await;
    helper.say(REFUSED, 2, &[5]).await;
    run.expect(Event::Closed).await;
    assert_eq!(ask(&mut client).await, "busy\n");

    let held: Vec<_> = (0..PLACES).map(|_| run.client()).collect();
    let mut client = run.tcp_client().await;
    run.expect(Event::Closed).await;
    assert_eq!(ask(&mut client).await, "busy\n");
    assert_eq!(run.relay.counts().await.open, PLACES);

    // One that waited when the run ended.
    drop(held);
    for _ in 0..PLACES {
        run.expect(Event::Closed).await;
    }
    let mut client = run.tcp_client().await;
    run.relay.cancel().await;
    assert_eq!(run.told(), [Event::Closed]);
    assert_eq!(ask(&mut client).await, "failed\n");
    let mut client = run.tcp_client().await;
    assert_eq!(run.told(), [Event::Closed]);
    assert_eq!(ask(&mut client).await, "failed\n");
}

#[tokio::test]
async fn another_service_is_asked_who_it_is() {
    let (mut run, mut helper) = Run::ready("r-from", Protocol::Http).await;
    let connect = |line: &'static str| {
        let (mut ours, theirs) = duplex(4096);
        run.relay.forward(Incoming::Service(Box::new(theirs)));
        async move {
            ours.write_all(line.as_bytes()).await.unwrap();
            ours
        }
    };
    let (web, other) = (connect("{\"from\":\"web\"}\n").await, connect("{\"from\":\"api\"}\n").await);
    helper.open(1).await;
    let answer = async |mut stream: DuplexStream, length: usize| {
        let mut line = vec![0; length];
        stream.read_exact(&mut line).await.unwrap();
        (stream, String::from_utf8(line).unwrap())
    };
    let (web, line) = answer(web, 12).await;
    assert_eq!(line, "{\"ok\":true}\n");
    assert_eq!(answer(other, 35).await.1, "{\"ok\":false,\"reason\":\"notAllowed\"}\n");
    let refused = connect("{\"from\":\"web\"}\n").await;
    helper.expect(OPEN, 2, b"").await;
    assert_eq!(run.relay.counts().await.from, [("web".to_owned(), 2)]);
    helper.say(REFUSED, 2, &[4]).await;
    assert_eq!(answer(refused, 31).await.1, "{\"ok\":false,\"reason\":\"failed\"}\n");
    run.expect(Event::Closed).await;
    run.expect(Event::Closed).await;
    assert_eq!(run.relay.counts().await.from, [("web".to_owned(), 1)]);

    let (mut reading, mut writing) = Conn::Link(Box::new(web)).split();
    writing.write(b"select").await.unwrap();
    helper.expect(DATA, 1, b"select").await;
    helper.say(DATA, 1, b"rows").await;
    helper.say(END, 1, b"").await;
    assert_eq!(text(&mut reading).await.unwrap(), "rows");
    writing.end().await.unwrap();
    run.expect(Event::Closed).await;
    assert!(run.is_empty());
}

#[tokio::test]
async fn the_service_reaches_its_targets() {
    let mut run = Run::new("r-out", Protocol::Tcp);
    let mut helper = run.outer().await;
    helper.say(OPEN, 1, b"log").await;
    run.expect(Event::TargetWaitBegin).await;
    let stream = run.target(1).await;
    let counts = run.relay.counts().await;
    assert_eq!((counts.open, counts.targets[1].waiting, counts.targets[1].open), (0, 1, 0));
    let (mut reading, mut writing) = accept(stream).await;
    helper.expect(OPENED, 1, b"").await;
    assert_eq!(run.told(), [Event::TargetWaitEnd]);
    helper.say(DATA, 1, b"line").await;
    helper.say(END, 1, b"").await;
    assert_eq!(text(&mut reading).await.unwrap(), "line");
    writing.write(b"kept").await.unwrap();
    writing.end().await.unwrap();
    helper.expect(DATA, 1, b"kept").await;
    helper.expect(END, 1, b"").await;
    let counts = run.relay.counts().await;
    let target = &counts.targets[1];
    assert_eq!((target.open, target.waiting, target.total, target.failed), (0, 0, 1, 0));
    assert!(target.last_activity_ms.is_some() && target.last_failure.is_none());
    assert_eq!(counts.targets[0], Target { name: "api".into(), ..Target::default() });
    assert_eq!(counts.last_activity_ms, 0, "the address has not moved");

    // What a target says reaches the service, and the record of failures.
    helper.say(OPEN, 2, b"log").await;
    run.target(1).await.write_all(b"{\"ok\":false,\"reason\":\"refused\"}\n").await.unwrap();
    helper.expect(REFUSED, 2, &[3]).await;
    run.targets.remove(1);
    helper.say(OPEN, 3, b"log").await;
    helper.expect(REFUSED, 3, &[2]).await;
    let target = run.relay.counts().await.targets.remove(1);
    assert_eq!((target.total, target.failed, target.last_failure.as_deref()), (3, 2, Some("stopped")));
    use Event::{TargetWaitBegin as Begin, TargetWaitEnd as End};
    assert_eq!(run.told(), [Begin, End, Begin, End]);

    // The service gives up: the target learns it, and it is no failure.
    helper.say(OPEN, 4, b"api").await;
    let mut stream = run.target(0).await;
    helper.say(RESET, 4, b"").await;
    assert_eq!(timeout(PATIENCE, stream.read(&mut [0])).await.unwrap().unwrap(), 0);
    run.expect(Begin).await;
    run.expect(End).await;
    let target = run.relay.counts().await.targets.remove(0);
    assert_eq!((target.total, target.failed, target.waiting), (1, 0, 0));
    assert!(run.is_empty());
}

#[tokio::test]
async fn sixty_four_to_a_target() {
    let mut run = Run::new("r-64", Protocol::Tcp);
    let mut helper = run.outer().await;
    let (mut held, mut waiting) = (Vec::new(), Vec::new());
    for id in 1..=64 {
        helper.say(OPEN, id, b"api").await;
        let stream = run.target(0).await;
        // Half of them wait: they count too.
        if id % 2 == 0 {
            held.push(accept(stream).await);
            helper.expect(OPENED, id, b"").await;
        } else {
            waiting.push(stream);
        }
    }
    helper.say(OPEN, 65, b"api").await;
    helper.expect(REFUSED, 65, &[5]).await;
    // The others stay, and another target has room.
    helper.say(OPEN, 66, b"log").await;
    let _log = accept(run.target(1).await).await;
    helper.expect(OPENED, 66, b"").await;
    let (_, writing) = &mut held[0];
    writing.write(b"still").await.unwrap();
    helper.expect(DATA, 2, b"still").await;
    let target = run.relay.counts().await.targets.remove(0);
    assert_eq!((target.open, target.waiting, target.total, target.failed), (32, 32, 65, 1));
    assert_eq!(target.last_failure.as_deref(), Some("busy"));
    // One that ends makes room.
    helper.say(RESET, 1, b"").await;
    let mut given_up = waiting.remove(0);
    assert_eq!(timeout(PATIENCE, given_up.read(&mut [0])).await.unwrap().unwrap(), 0);
    run.settle(|counts| counts.targets[0].waiting == 31).await;
    helper.say(OPEN, 67, b"api").await;
    let _stream = run.target(0).await;
    assert_eq!(run.relay.counts().await.targets[0].failed, 1);
    run.relay.cancel().await;
    assert!(run.is_empty());
}

/// A connection that turns from a waiting into an open one is at no moment in
/// neither count, where one more could slip in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn answers_that_come_with_new_requests_let_no_more_in() {
    for round in 0..30 {
        let mut run = Run::new(&format!("r-in{round}"), Protocol::Tcp);
        let mut helper = run.outer().await;
        let mut waiting = Vec::new();
        for id in 1..=64 {
            helper.say(OPEN, id, b"api").await;
            waiting.push(run.target(0).await);
        }
        let accepting: Vec<_> = waiting.into_iter().map(|stream| tokio::spawn(accept(stream))).collect();
        for id in 65..=128 {
            helper.say(OPEN, id, b"api").await;
        }
        let mut held = Vec::new();
        for task in accepting {
            held.push(task.await.unwrap());
        }
        run.settle(|counts| counts.targets[0].total == 128).await;
        assert_eq!(run.relay.counts().await.targets[0].failed, 64, "round {round}: refused of the 64 more");
        run.settle(|counts| counts.targets[0].waiting == 0 && counts.targets[0].open == 64).await;
        for _ in 0..128 {
            let (kind, id, content) = helper.read().await.unwrap();
            let expected = if id <= 64 { (OPENED, vec![]) } else { (REFUSED, vec![5]) };
            assert_eq!((kind, content), expected, "round {round}, {id}");
        }
        run.relay.cancel().await;
        assert!(run.is_empty());
    }
}

#[tokio::test]
async fn both_directions_share_200_places() {
    let (mut run, _helper) = Run::ready("r-200", Protocol::Tcp).await;
    let mut outer = run.outer().await;
    let _held: Vec<_> = (0..PLACES - 1).map(|_| run.client()).collect();
    outer.say(OPEN, 1, b"api").await;
    let _stream = run.target(0).await;
    outer.say(OPEN, 2, b"api").await;
    outer.expect(REFUSED, 2, &[5]).await;
    let (mut reading, _writing) = run.client();
    is_reset(text(&mut reading).await);
    assert_eq!(run.told(), [Event::TargetWaitBegin, Event::Closed]);
    run.relay.cancel().await;
    let told = run.told();
    assert_eq!(told.iter().filter(|event| **event == Event::Closed).count(), PLACES - 1);
    assert_eq!(told.iter().filter(|event| **event == Event::TargetWaitEnd).count(), 1);
    assert_eq!(told.len(), PLACES);
    assert!(run.is_empty());
}

/// One connection of each kind in each state in which `cancel` can find it, and
/// each time as many ends as beginnings.
#[tokio::test]
async fn cancel_ends_everything_at_every_point() {
    // Without a helper, and twice.
    let mut run = Run::new("r-c0", Protocol::Tcp);
    let _client = run.client();
    run.relay.cancel().await;
    run.relay.cancel().await;
    run.relay.finish(PATIENCE).await;
    assert_eq!(run.told(), [Event::Closed]);

    for during_finish in [false, true] {
        let label = if during_finish { "r-c2" } else { "r-c1" };
        let mut run = Run::new(label, Protocol::Tcp);
        // A narrow pipe, so that a helper that does not read is felt at once.
        let (mut helper, attached) = Helper::new(100);
        run.relay.inner(attached);
        let mut outer = run.outer().await;
        let mut clients = Vec::new();
        for id in 1..=6 {
            clients.push(run.client());
            helper.open(id).await;
        }
        // 1: the client has ended. 2: the service has.
        clients[0].1.end().await.unwrap();
        helper.expect(END, 1, b"").await;
        helper.say(END, 2, b"").await;
        assert_eq!(text(&mut clients[1].0).await.unwrap(), "");
        // 3: the client does not read. 4: the service does not give room.
        for _ in 0..200 {
            helper.say(DATA, 3, &[3; 1000]).await;
        }
        let stuffed = async {
            let _ = clients[3].1.write(&[4; 200_000]).await;
        };
        let taken = async {
            let mut count = 0;
            while count < 65536 {
                let (kind, id, content) = helper.read().await.unwrap();
                if kind == DATA {
                    assert_eq!(id, 4);
                    count += content.len();
                }
            }
        };
        tokio::select! { () = stuffed => unreachable!("the window"), () = taken => {} }
        // 7: no answer. 8: the helper does not read, so OPEN is not written.
        clients.push(run.client());
        helper.expect(OPEN, 7, b"").await;
        clients[4].1.write(&[5; 5000]).await.unwrap();
        clients.push(run.client());
        // Another service that has not said its line.
        let (_peer, stream) = duplex(100);
        run.relay.forward(Incoming::Service(Box::new(stream)));
        // To a target: one waits, one is open, one gets nothing read.
        outer.say(OPEN, 1, b"api").await;
        let _waits = run.target(0).await;
        let mut open = Vec::new();
        for id in 2..=3 {
            outer.say(OPEN, id, b"api").await;
            open.push(accept(run.target(0).await).await);
            outer.expect(OPENED, id, b"").await;
        }
        for _ in 0..200 {
            outer.say(DATA, 3, &[3; 1000]).await;
        }
        let begun = run.told();
        assert_eq!(begun.iter().filter(|event| **event == Event::TargetWaitBegin).count(), 3);
        assert_eq!(begun.iter().filter(|event| **event == Event::TargetWaitEnd).count(), 2);
        assert_eq!(begun.len(), 5);

        if during_finish {
            assert!(timeout(Duration::from_millis(100), run.relay.finish(PATIENCE)).await.is_err());
        }
        timeout(Duration::from_secs(2), run.relay.cancel()).await.expect("it waits for nobody");
        let told = run.told();
        assert_eq!(told.iter().filter(|event| **event == Event::Closed).count(), 9, "{told:?}");
        assert_eq!(told.iter().filter(|event| **event == Event::TargetWaitEnd).count(), 1);
        assert_eq!(told.len(), 10);
        assert!(run.is_empty());
        assert!(text(&mut clients[2].0).await.is_err(), "a cut answer is no whole one");
        assert!(text(&mut open[1].0).await.is_err());
        // What still comes is refused, and told once.
        let (mut reading, _writing) = run.client();
        assert_eq!(run.told(), [Event::Closed]);
        is_reset(text(&mut reading).await);
        run.relay.cancel().await;
        assert_eq!(run.told(), []);
    }
}

#[tokio::test(start_paused = true)]
async fn finish_delivers_what_the_service_has_sent() {
    let (mut run, mut helper) = Run::ready("r-fin", Protocol::Tcp).await;
    let mut clients: Vec<_> = (0..3).map(|_| run.client()).collect();
    for id in 1..=3 {
        helper.open(id).await;
        helper.say(DATA, id, &[b'x'; 3000]).await;
        helper.say(END, id, b"").await;
    }
    // 1 has read and said nothing about its own end, 2 reads now, 3 never does.
    assert_eq!(text(&mut clients[0].0).await.unwrap().len(), 3000);
    let start = Instant::now();
    let limit = Duration::from_secs(3);
    let ended = async {
        assert_eq!(text(&mut clients[1].0).await.unwrap().len(), 3000);
        // The input of the helper ends after the resets, and it goes.
        while helper.read().await.is_some() {}
        assert_eq!(start.elapsed(), limit);
        helper.output = None;
    };
    tokio::join!(run.relay.finish(limit), ended);
    assert_eq!(start.elapsed(), limit, "a helper that ends is not waited for");
    assert_eq!(run.told(), [Event::Closed, Event::Closed, Event::Closed]);
    is_reset(text(&mut clients[2].0).await);

    // With nothing left it does not wait, but for a helper that does not end.
    let (mut run, _helper) = Run::ready("r-fin2", Protocol::Tcp).await;
    let start = Instant::now();
    run.relay.finish(limit).await;
    assert_eq!(start.elapsed(), HELPER_END);
    assert_eq!(run.told(), []);
}

#[tokio::test]
async fn a_helper_that_ends_or_lies_is_told_once() {
    // The outer one says it where its start waits.
    let run = Run::new("r-br0", Protocol::Tcp);
    let (mut helper, attached) = Helper::new(100);
    let ready = run.relay.outer(attached);
    helper.errors.send("hamn-helper: cannot listen\n".into()).unwrap();
    helper.output = None;
    let why = timeout(PATIENCE, ready).await.unwrap().unwrap().unwrap_err();
    assert_eq!(why, "the connection helper has ended: hamn-helper: cannot listen");

    for lies in [false, true] {
        let (mut run, mut helper) = Run::ready(if lies { "r-br1" } else { "r-br2" }, Protocol::Tcp).await;
        let mut outer = run.outer().await;
        let (mut reading, _writing) = run.client();
        helper.open(1).await;
        outer.say(OPEN, 1, b"api").await;
        let (_target_reads, mut target) = accept(run.target(0).await).await;
        outer.expect(OPENED, 1, b"").await;
        run.told();
        helper.say(DATA, 1, b"half").await;
        if lies {
            helper.say(OPENED, 9, b"").await;
        } else {
            helper.output = None;
        }
        // What came before is delivered, and no end is made up.
        let mut buffer = [0; 9];
        assert_eq!(timeout(PATIENCE, reading.read(&mut buffer)).await.unwrap().unwrap(), 4);
        is_reset(timeout(PATIENCE, reading.read(&mut buffer)).await.unwrap());
        let mut told = vec![run.events.recv().await.unwrap(), run.events.recv().await.unwrap()];
        told.sort_by_key(|event| *event == Event::Closed);
        let why = if lies {
            "the connection helper broke the protocol: a frame for a connection that was never opened"
        } else {
            "the connection helper has ended"
        };
        assert_eq!(told, [Event::Broken(why.into()), Event::Closed]);
        // Nothing new to the service, and the other helper goes on.
        let (mut reading, _writing) = run.client();
        is_reset(text(&mut reading).await);
        run.expect(Event::Closed).await;
        target.write(b"on").await.unwrap();
        outer.expect(DATA, 1, b"on").await;
        assert!(run.relay.ports().await.is_empty());
        drop(outer);
        while !run.is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(run.told(), [], "Broken once");
    }
}

/// A frame of the helper in one of Docker, on standard output.
fn docker(kind: u8, id: u32, content: &[u8]) -> Vec<u8> {
    let mut frame = (content.len() as u32).to_be_bytes().to_vec();
    frame[0] = kind;
    frame.extend(id.to_be_bytes());
    frame.extend(content);
    [&[1, 0, 0, 0][..], &(frame.len() as u32).to_be_bytes(), &frame].concat()
}

/// Through the real reader of an attachment: a client does not hang any longer
/// than its helper lives, and a stream that breaks off is told from its end.
#[tokio::test]
async fn an_end_of_the_attachment_is_told_at_once() {
    const UPGRADED: &[u8] = b"HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n";
    for (label, last, why) in [
        ("r-end", &b""[..], "the connection helper has ended"),
        ("r-cut", b"\x01\0\0", "the stream of the connection helper broke: unexpected end of file"),
    ] {
        let (end, mut ended) = mpsc::unbounded_channel();
        let reach = small::serve(move |_, mut stream| {
            let end = end.clone();
            async move {
                stream.write_all(&[UPGRADED, &docker(READY, 0, b"")].concat()).await.unwrap();
                stream.read_exact(&mut [0; 8]).await.unwrap();
                stream.write_all(&docker(OPENED, 1, b"")).await.unwrap();
                stream.write_all(last).await.unwrap();
                end.send(Instant::now()).unwrap();
            }
        })
        .await;
        let mut run = Run::new(label, Protocol::Tcp);
        run.relay.inner(Engine::new(reach).unwrap().attach("a", true).await.unwrap());
        run.expect(Event::Ready).await;
        let mut client = run.tcp_client().await;
        run.expect(Event::Broken(why.into())).await;
        assert!(ended.recv().await.unwrap().elapsed() < HELPER_END / 2);
        is_reset(timeout(PATIENCE, client.read(&mut [0])).await.unwrap());
    }
}

/// While the service takes nothing, so that nothing is read from the caller.
#[tokio::test(start_paused = true)]
async fn a_service_that_is_gone_does_not_keep_its_place() {
    let (mut run, mut helper) = Run::ready("r-dead", Protocol::Tcp).await;
    let (reading, mut writing) = run.client();
    helper.open(1).await;
    // More than the window; nothing is confirmed.
    assert!(timeout(Duration::from_secs(1), writing.write(&[0; 80_000])).await.is_err());
    drop((reading, writing));
    timeout(2 * LINGER, run.expect(Event::Closed)).await.unwrap();
    assert!(run.is_empty());
}

/// It has our end and has sent its own: it goes, however long the service takes.
#[tokio::test(start_paused = true)]
async fn a_service_that_closes_after_both_ends_loses_nothing() {
    const ALL: usize = 65536 + 900;
    let (mut run, mut helper) = Run::ready("r-both", Protocol::Tcp).await;
    let (mut reading, mut writing) = run.client();
    helper.open(1).await;
    helper.say(END, 1, b"").await;
    assert_eq!(text(&mut reading).await.unwrap(), "");
    timeout(PATIENCE, async {
        writing.write(&[b'x'; ALL]).await.unwrap();
        writing.end().await.unwrap();
    })
    .await
    .expect("what the window leaves fits into the channel");
    drop((reading, writing));
    sleep(4 * LINGER).await;
    let mut got = 0;
    loop {
        match helper.read().await.unwrap() {
            (DATA, 1, bytes) => {
                got += bytes.len();
                helper.say(CREDIT, 1, &(bytes.len() as u32).to_be_bytes()).await;
            }
            last => break assert_eq!(last, (END, 1, Vec::new())),
        }
    }
    assert_eq!(got, ALL);
    run.expect(Event::Closed).await;
}

/// The service resets before the end of the client could be written to it.
#[tokio::test(start_paused = true)]
async fn a_reset_that_crosses_the_end_of_the_client_is_told() {
    let mut run = Run::new("r-cross", Protocol::Tcp);
    let (mut helper, attached) = Helper::new(64);
    run.relay.inner(attached);
    helper.say(READY, 0, b"").await;
    run.expect(Event::Ready).await;
    let mut client = run.tcp_client().await;
    helper.open(1).await;
    // Nobody empties the pipe that this fills, so the helper is told no more.
    let (_other_reads, mut other) = run.client();
    helper.open(2).await;
    other.write(&[7; 1000]).await.unwrap();
    sleep(Duration::from_millis(10)).await;
    client.shutdown().await.unwrap();
    sleep(Duration::from_millis(10)).await;
    helper.say(END, 1, b"").await;
    sleep(Duration::from_millis(10)).await;
    assert_eq!(run.told(), []);
    helper.say(RESET, 1, b"").await;
    run.expect(Event::Closed).await;
}

#[tokio::test(start_paused = true)]
async fn the_ports_of_a_service() {
    let run = Run::new("r-port", Protocol::Tcp);
    assert!(run.relay.ports().await.is_empty(), "no helper");
    let (mut helper, attached) = Helper::new(100);
    run.relay.inner(attached);
    let answer = async {
        helper.expect(ASK, 0, b"").await;
        helper.say(ASK, 0, &[0, 80, 31, 144]).await;
    };
    assert_eq!(tokio::join!(run.relay.ports(), answer).0, [80, 8080]);
    let start = Instant::now();
    assert!(run.relay.ports().await.is_empty());
    assert_eq!(start.elapsed(), PORTS);
}

#[tokio::test]
async fn a_dropped_relay_resets_and_says_nothing() {
    let (mut run, mut helper) = Run::ready("r-drop", Protocol::Tcp).await;
    let (mut reading, _writing) = run.client();
    helper.open(1).await;
    drop(run.relay);
    is_reset(text(&mut reading).await);
    while helper.read().await.is_some() {}
    assert_eq!(timeout(PATIENCE, run.events.recv()).await.unwrap(), None);
}

#[cfg(unix)]
#[path = "relay_helper_tests.rs"]
mod real_helper;
