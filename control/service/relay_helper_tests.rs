//! The relay with the real helper as a process of this computer, and a service
//! in this one. `HAMN_HELPER_TEST_PROGRAM` is the helper (`make -C guest
//! helper`), `cargo test ... -- --ignored service::relay::tests::real_helper`.
use super::*;
use std::process::Stdio;
use tokio::{
    process::{Child, Command},
    task::JoinSet,
};

const MANY: usize = 1 << 20;

/// Every place of a stream has a byte that a neighbour or another stream has
/// not, so that nothing lost, doubled or mixed up passes.
fn pattern(stream: usize, from: usize, count: usize) -> Vec<u8> {
    (from..from + count).map(|at| ((at * 31 + (at >> 8) * 7 + stream * 101) % 251) as u8).collect()
}
async fn send_pattern(stream: &mut (impl AsyncWriteExt + Unpin), number: usize, total: usize) {
    for from in (0..total).step_by(50_000) {
        stream.write_all(&pattern(number, from, (total - from).min(50_000))).await.unwrap();
    }
}
async fn expect_pattern(stream: &mut (impl AsyncReadExt + Unpin), number: usize) -> usize {
    let (mut at, mut buffer) = (0, vec![0; 70_000]);
    loop {
        let count = stream.read(&mut buffer).await.unwrap();
        assert!(buffer[..count] == pattern(number, at, count), "stream {number} from {at}");
        at += count;
        if count == 0 {
            return at;
        }
    }
}

fn helper(arguments: &[String]) -> (Child, Attached) {
    let program = std::env::var_os("HAMN_HELPER_TEST_PROGRAM").expect("HAMN_HELPER_TEST_PROGRAM");
    let mut child = Command::new(program)
        .args(arguments)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let (sender, errors) = watch::channel(String::new());
    let (mut output, mut said) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let (mut told, theirs) = duplex(1 << 16);
    tokio::spawn(async move {
        let _ = tokio::io::copy(&mut output, &mut told).await;
        let mut text = String::new();
        let _ = said.read_to_string(&mut text).await;
        eprint!("{text}");
        // As in the one stream of an attachment: the output ends after them, and
        // whoever tells them does not go before its reader.
        sender.send_replace(text);
        drop(told);
        sender.closed().await;
    });
    let input = child.stdin.take().unwrap();
    (child, Attached { output: Box::pin(theirs), errors, input: Box::pin(input) })
}
async fn exit(mut child: Child) {
    let status = timeout(PATIENCE, child.wait()).await.expect("it ends with its input").unwrap();
    assert_eq!(status.code(), Some(0));
}

/// Does what the first byte of a connection says. The second is its number.
/// A client that resets ends any of it.
async fn serve(mut stream: TcpStream, resets_seen: mpsc::UnboundedSender<io::ErrorKind>) {
    let mut order = [0; 2];
    if stream.read_exact(&mut order).await.is_err() {
        return;
    }
    let number = usize::from(order[1]);
    let (mut read, mut write) = stream.split();
    match order[0] {
        // Echo to the end of the client, then end.
        b'e' => {
            if tokio::io::copy(&mut read, &mut write).await.is_ok() {
                let _ = write.shutdown().await;
            }
        }
        // Say everything first, end, and then listen.
        b'f' => {
            send_pattern(&mut write, number, MANY).await;
            write.shutdown().await.unwrap();
            assert_eq!(expect_pattern(&mut read, number + 1).await, MANY);
        }
        // Send without an end.
        b's' => while write.write_all(&[7; 65536]).await.is_ok() {},
        // Read nothing more.
        b'h' => std::future::pending().await,
        b'r' => drop(stream.set_zero_linger()),
        // Read until the client is gone.
        b'w' => {
            let mut buffer = vec![0; 65536];
            loop {
                match read.read(&mut buffer).await {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(error) => {
                        let _ = resets_seen.send(error.kind());
                        break;
                    }
                }
            }
        }
        // Swallow until the end, and say how much it was.
        b'c' => {
            if let Ok(count) = tokio::io::copy(&mut read, &mut tokio::io::sink()).await {
                let _ = write.write_all(&count.to_be_bytes()).await;
            }
        }
        order => panic!("{order}"),
    }
}

struct World {
    run: Run,
    helper: Child,
    address: TcpListener,
    resets_seen: mpsc::UnboundedReceiver<io::ErrorKind>,
}
impl World {
    async fn new(label: &str) -> Self {
        // Three for each connection, all in this process.
        // SAFETY: a valid structure for both calls.
        unsafe {
            let mut limit: libc::rlimit = std::mem::zeroed();
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit), 0);
            limit.rlim_cur = limit.rlim_max.min(4096);
            assert_eq!(libc::setrlimit(libc::RLIMIT_NOFILE, &limit), 0);
        }
        let service = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = service.local_addr().unwrap().port().to_string();
        let (sender, resets_seen) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let stream = service.accept().await.unwrap().0;
                tokio::spawn(serve(stream, sender.clone()));
            }
        });
        let mut run = Run::new(label, Protocol::Tcp);
        let (helper, attached) = helper(&["inner".into(), port]);
        run.relay.inner(attached);
        run.expect(Event::Ready).await;
        // The connection that the helper has tried the port with.
        Self { run, helper, address: TcpListener::bind("127.0.0.1:0").await.unwrap(), resets_seen }
    }
    async fn client(&self, order: u8, number: usize) -> TcpStream {
        let mut client = TcpStream::connect(self.address.local_addr().unwrap()).await.unwrap();
        self.run.relay.forward(Incoming::Client(Conn::client(self.address.accept().await.unwrap().0).unwrap()));
        client.write_all(&[order, number as u8]).await.unwrap();
        client
    }
    async fn expect_closed(&mut self, count: usize) {
        for _ in 0..count {
            self.run.expect(Event::Closed).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs HAMN_HELPER_TEST_PROGRAM"]
async fn each_direction_ends_by_itself() {
    let mut world = World::new("rh-half").await;
    let client = world.client(b'e', 1).await;
    let (mut read, mut write) = client.into_split();
    let sent = async {
        send_pattern(&mut write, 1, 3 * MANY).await;
        write.shutdown().await.unwrap();
    };
    assert_eq!(tokio::join!(sent, expect_pattern(&mut read, 1)).1, 3 * MANY);
    world.expect_closed(1).await;

    let mut client = world.client(b'f', 2).await;
    assert_eq!(expect_pattern(&mut client, 2).await, MANY);
    assert_eq!(world.run.told(), [], "the client may still send");
    send_pattern(&mut client, 3, MANY).await;
    client.shutdown().await.unwrap();
    world.expect_closed(1).await;

    timeout(Duration::from_secs(3), world.run.relay.finish(PATIENCE)).await.unwrap();
    assert_eq!(world.run.told(), []);
    exit(world.helper).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs HAMN_HELPER_TEST_PROGRAM"]
async fn resets_in_both_directions() {
    let mut world = World::new("rh-rst").await;
    let mut client = world.client(b'r', 0).await;
    is_reset(timeout(PATIENCE, client.read(&mut [0])).await.unwrap());
    world.expect_closed(1).await;

    let mut client = world.client(b'w', 0).await;
    client.write_all(&[1; 1000]).await.unwrap();
    client.set_zero_linger().unwrap();
    sleep(Duration::from_millis(50)).await;
    drop(client);
    let seen = timeout(PATIENCE, world.resets_seen.recv()).await.unwrap();
    assert_eq!(seen, Some(io::ErrorKind::ConnectionReset));
    world.expect_closed(1).await;
    world.run.relay.cancel().await;
    exit(world.helper).await;
}

/// All 200 places: some whose client reads nothing, some whose service reads
/// nothing, and the others go on with every byte in its place.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs HAMN_HELPER_TEST_PROGRAM"]
async fn two_hundred_connections_of_which_some_stand_still() {
    for finish in [false, true] {
        let mut world = World::new(if finish { "rh-200f" } else { "rh-200c" }).await;
        let mut still = Vec::new();
        for number in 0..10 {
            still.push(world.client(b's', number).await);
            let mut client = world.client(b'h', number).await;
            // As much as fits anywhere on the way.
            let stuffing = async { while client.write_all(&[1; 65536]).await.is_ok() {} };
            let _ = timeout(Duration::from_millis(20), stuffing).await;
            still.push(client);
        }
        let mut others = JoinSet::new();
        for number in 0..PLACES - still.len() {
            let (mut read, mut write) = world.client(b'e', number).await.into_split();
            others.spawn(async move {
                let sent = async {
                    send_pattern(&mut write, number, MANY / 4).await;
                    write.shutdown().await.unwrap();
                };
                assert_eq!(tokio::join!(sent, expect_pattern(&mut read, number)).1, MANY / 4);
            });
        }
        let count = others.len();
        timeout(3 * PATIENCE, others.join_all()).await.expect("the others are held up");
        world.expect_closed(count).await;
        assert_eq!(world.run.relay.counts().await.open, still.len());

        let start = Instant::now();
        if finish {
            // The service does not end here, so they are all still there then.
            world.run.relay.finish(Duration::from_millis(300)).await;
            assert!(start.elapsed() >= Duration::from_millis(300));
        } else {
            world.run.relay.cancel().await;
        }
        assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
        assert_eq!(world.run.told().len(), still.len());
        assert!(world.run.is_empty());
        for client in &mut still {
            let read = async { tokio::io::copy(client, &mut tokio::io::sink()).await };
            is_reset(timeout(PATIENCE, read).await.unwrap());
        }
        exit(world.helper).await;
    }
}

/// Connections come and are given up without an end, more than there are places
/// or numbers under way.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs HAMN_HELPER_TEST_PROGRAM"]
async fn clients_that_come_and_go() {
    let mut world = World::new("rh-churn").await;
    let mut random = 88_172_645_463_325_252u64;
    for number in 0..2000 {
        // xorshift64
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let order = b"ehswrc"[(random % 6) as usize];
        let client = world.client(order, number).await;
        // A service that reads nothing learns of a reset only.
        if random & 64 == 0 || order == b'h' {
            client.set_zero_linger().unwrap();
        }
        if random & 128 == 0 {
            sleep(Duration::from_micros(random % 1000)).await;
        }
    }
    world.expect_closed(2000).await;
    assert!(world.run.is_empty());
    let mut client = world.client(b'e', 9).await;
    send_pattern(&mut client, 9, 1000).await;
    client.shutdown().await.unwrap();
    assert_eq!(expect_pattern(&mut client, 9).await, 1000);
    world.expect_closed(1).await;
    world.run.relay.cancel().await;
    assert_eq!(world.run.told(), []);
    exit(world.helper).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs HAMN_HELPER_TEST_PROGRAM"]
async fn the_outer_helper_asks_for_targets() {
    let mut run = Run::new("rh-out", Protocol::Tcp);
    let port = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let ports = [port(), port()];
    let (helper, attached) =
        helper(&["outer".into(), format!("127.0.0.1:{}=api", ports[0]), format!("127.0.0.1:{}=log", ports[1])]);
    let ready = timeout(PATIENCE, run.relay.outer(attached)).await.unwrap().unwrap();
    assert_eq!(ready, Ok(()));

    let mut service = TcpStream::connect(("127.0.0.1", ports[1])).await.unwrap();
    let (mut reading, mut writing) = accept(run.target(1).await).await;
    let ask = async {
        send_pattern(&mut service, 1, MANY).await;
        service.shutdown().await.unwrap();
        expect_pattern(&mut service, 2).await
    };
    let target = async {
        let (mut got, mut buffer) = (Vec::<u8>::new(), vec![0; 65536]);
        while let count @ 1.. = reading.read(&mut buffer).await.unwrap() {
            got.extend(&buffer[..count]);
        }
        assert!(got == pattern(1, 0, MANY));
        writing.write(&pattern(2, 0, MANY)).await.unwrap();
        writing.end().await.unwrap();
    };
    assert_eq!(timeout(PATIENCE, async { tokio::join!(ask, target).0 }).await.unwrap(), MANY);

    // Refused by the target: a reset. Given up by the service: the target hears.
    let mut service = TcpStream::connect(("127.0.0.1", ports[0])).await.unwrap();
    run.target(0).await.write_all(b"{\"ok\":false,\"reason\":\"busy\"}\n").await.unwrap();
    is_reset(timeout(PATIENCE, service.read(&mut [0])).await.unwrap());
    let service = TcpStream::connect(("127.0.0.1", ports[0])).await.unwrap();
    let mut stream = run.target(0).await;
    service.set_zero_linger().unwrap();
    drop(service);
    // poll() of macOS shows the helper no reset before it reads.
    if cfg!(target_os = "linux") {
        assert_eq!(timeout(PATIENCE, stream.read(&mut [0])).await.unwrap().unwrap(), 0);
    } else {
        drop(stream);
    }

    // 64 wait, one more is refused at once.
    let mut waiting = Vec::new();
    for _ in 0..TARGET_PLACES {
        waiting.push((TcpStream::connect(("127.0.0.1", ports[0])).await.unwrap(), run.target(0).await));
    }
    let mut service = TcpStream::connect(("127.0.0.1", ports[0])).await.unwrap();
    is_reset(timeout(PATIENCE, service.read(&mut [0])).await.unwrap());
    let api = run.relay.counts().await.targets.remove(0);
    let failed = if cfg!(target_os = "linux") { 2 } else { 3 };
    assert_eq!((api.waiting, api.open, api.total, api.failed), (64, 0, 67, failed));
    run.relay.finish(PATIENCE).await;
    let told = run.told();
    let count = |event| told.iter().filter(|told| **told == event).count();
    assert_eq!((count(Event::TargetWaitBegin), count(Event::TargetWaitEnd), told.len()), (67, 67, 134));
    exit(helper).await;
}

/// Prints MB/s, first of this computer without the relay.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a measurement; needs HAMN_HELPER_TEST_PROGRAM"]
async fn throughput() {
    const EACH: Duration = Duration::from_secs(3);
    async fn load(clients: Vec<TcpStream>, up: bool) -> f64 {
        let start = Instant::now();
        let mut tasks = JoinSet::new();
        for mut client in clients {
            tasks.spawn(async move {
                let (mut moved, mut buffer) = (0, vec![0; 65536]);
                while start.elapsed() < EACH {
                    moved += if up {
                        client.write_all(&buffer).await.unwrap();
                        buffer.len()
                    } else {
                        client.read(&mut buffer).await.unwrap()
                    };
                }
                if up {
                    // Until the service has it.
                    client.shutdown().await.unwrap();
                    assert_eq!(client.read_u64().await.unwrap(), moved as u64);
                }
                moved
            });
        }
        let moved: usize = tasks.join_all().await.iter().sum();
        moved as f64 / start.elapsed().as_secs_f64() / 1e6
    }
    let world = World::new("rh-speed").await;
    let direct = TcpListener::bind("127.0.0.1:0").await.unwrap();
    for (up, order) in [(false, b's'), (true, b'c')] {
        for count in [1, 50] {
            let (mut plain, mut relayed) = (Vec::new(), Vec::new());
            for number in 0..count {
                let mut client = TcpStream::connect(direct.local_addr().unwrap()).await.unwrap();
                tokio::spawn(serve(direct.accept().await.unwrap().0, mpsc::unbounded_channel().0));
                client.write_all(&[order, 0]).await.unwrap();
                plain.push(client);
                // One that streams already would be measured with the other.
                if up {
                    relayed.push(world.client(order, number).await);
                }
            }
            let plain = load(plain, up).await;
            if !up {
                for number in 0..count {
                    relayed.push(world.client(order, number).await);
                }
            }
            let relayed = load(relayed, up).await;
            eprintln!("up={up} connections={count}: direct {plain:.0} MB/s, relayed {relayed:.0} MB/s");
        }
    }
    // The time of one byte there and back, with nothing else under way.
    let mut client = world.client(b'e', 0).await;
    let start = Instant::now();
    for _ in 0..2000 {
        client.write_all(b"x").await.unwrap();
        client.read_exact(&mut [0]).await.unwrap();
    }
    eprintln!("round trip {:?}", start.elapsed() / 2000);
    world.run.relay.cancel().await;
    exit(world.helper).await;
}
