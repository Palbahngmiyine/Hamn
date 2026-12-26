use super::*;
use std::time::Instant;
use tokio::{net::TcpListener, time::sleep};

const SOON: Duration = Duration::from_millis(100);

/// A connection of a client as it is accepted, and the client.
async fn tcp() -> (Conn, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
    (Conn::client(listener.accept().await.unwrap().0).unwrap(), client)
}
fn link() -> (Conn, Conn) {
    let (a, b) = tokio::io::duplex(4096);
    (Conn::Link(Box::new(a)), Conn::Link(Box::new(b)))
}
async fn rest(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await.map(|_| bytes)
}
async fn all(reading: &mut Reading) -> io::Result<Vec<u8>> {
    let (mut bytes, mut buffer) = (Vec::new(), [0; 1000]);
    loop {
        match reading.read(&mut buffer).await? {
            0 => return Ok(bytes),
            count => bytes.extend(&buffer[..count]),
        }
    }
}
fn is_reset<T: std::fmt::Debug>(result: io::Result<T>) {
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::ConnectionReset);
}
/// Writes until the sockets hold no more. Windows takes a write of any size
/// whole as long as less than its buffer waits, so that only a later one waits.
async fn fill(writing: &mut Writing) {
    let bytes = vec![1; 32 << 20];
    let most = if cfg!(windows) { 8 } else { 1 };
    for _ in 0..most {
        match timeout(SOON, writing.write(&bytes)).await {
            Ok(written) => written.unwrap(),
            Err(_) => return,
        }
    }
    panic!("nobody reads, and {most} times 32 MiB were taken");
}
/// Windows sends no reset for a socket that is closed after its end, also with a
/// zero linger. Whoever writes to it is told.
async fn fails_soon(what: &str, mut write: impl AsyncFnMut() -> io::Result<()>) {
    let start = Instant::now();
    let mut taken = 0;
    while write().await.is_ok() {
        taken += 1;
        assert!(start.elapsed() < FIRST_BYTES, "{what}: {taken} writes were taken");
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn each_direction_of_a_client_ends_by_itself() {
    let (conn, mut client) = tcp().await;
    let (mut reading, mut writing) = conn.split();
    client.write_all(b"question").await.unwrap();
    client.shutdown().await.unwrap();
    assert_eq!(all(&mut reading).await.unwrap(), b"question");
    writing.write(b"answer").await.unwrap();
    writing.end().await.unwrap();
    drop((reading, writing));
    assert_eq!(rest(&mut client).await.unwrap(), b"answer");

    let (conn, mut client) = tcp().await;
    let (mut reading, mut writing) = conn.split();
    writing.write(b"first").await.unwrap();
    writing.end().await.unwrap();
    assert_eq!(rest(&mut client).await.unwrap(), b"first");
    client.write_all(b"later").await.unwrap();
    drop(client);
    assert_eq!(all(&mut reading).await.unwrap(), b"later");
}

#[tokio::test]
async fn a_client_is_reset_by_everything_but_an_end() {
    let (conn, mut client) = tcp().await;
    drop(conn);
    is_reset(rest(&mut client).await);

    for dropped_first in [true, false] {
        let (conn, mut client) = tcp().await;
        let (reading, mut writing) = conn.split();
        writing.write(b"half").await.unwrap();
        if dropped_first {
            drop(reading);
            writing.reset();
        } else {
            drop(writing);
            drop(reading);
        }
        let mut buffer = [0; 4];
        // The bytes may be lost by the reset; an end must not be seen.
        if let Ok(count) = client.read(&mut buffer).await {
            assert_eq!(buffer[..count], *b"half");
            is_reset(client.read(&mut buffer).await);
        }
    }
    // Also after an end, when what follows it goes wrong.
    let (conn, mut client) = tcp().await;
    let (reading, mut writing) = conn.split();
    writing.end().await.unwrap();
    assert_eq!(client.read(&mut [0]).await.unwrap(), 0);
    drop(reading);
    writing.reset();
    sleep(SOON).await;
    if cfg!(windows) {
        fails_soon("a client after our end", async || client.write_all(b"x").await).await;
    } else {
        assert!(client.write_all(b"x").await.is_err());
    }
}

#[tokio::test]
async fn a_reset_of_the_client_is_seen_without_reading() {
    let (mut conn, client) = tcp().await;
    assert!(timeout(SOON, conn.gone()).await.is_err());
    client.set_zero_linger().unwrap();
    drop(client);
    timeout(FIRST_BYTES, conn.gone()).await.unwrap();

    // What it has sent is not read yet.
    let (conn, mut client) = tcp().await;
    let (mut reading, _writing) = conn.split();
    client.write_all(b"unread").await.unwrap();
    assert!(timeout(SOON, reading.gone()).await.is_err(), "input is no reset");
    client.set_zero_linger().unwrap();
    drop(client);
    timeout(FIRST_BYTES, reading.gone()).await.expect("a reset is seen while input waits");

    let (conn, mut client) = tcp().await;
    let (mut reading, mut writing) = conn.split();
    client.write_all(b"unread").await.unwrap();
    client.shutdown().await.unwrap();
    assert!(timeout(SOON, reading.gone()).await.is_err(), "an end is no reset");
    client.set_zero_linger().unwrap();
    drop(client);
    if cfg!(windows) {
        fails_soon("we after the end of a client", async || writing.write(b"x").await).await;
    }
    timeout(FIRST_BYTES, reading.gone()).await.expect("a reset after an end is seen");
}

#[tokio::test]
async fn arrived_waits_for_the_peers_system() {
    let (conn, mut client) = tcp().await;
    let (_reading, mut writing) = conn.split();
    timeout(SOON, writing.arrived()).await.unwrap();
    fill(&mut writing).await;
    assert_eq!(timeout(SOON, writing.arrived()).await.is_err(), cfg!(unix));
    let mut buffer = vec![0; 1 << 20];
    while timeout(SOON, client.read(&mut buffer)).await.is_ok() {}
    timeout(FIRST_BYTES, writing.arrived()).await.unwrap();
}

/// Its bytes under way will never be confirmed.
#[tokio::test]
async fn nothing_arrives_at_a_client_that_has_reset() {
    let (conn, client) = tcp().await;
    let (mut reading, mut writing) = conn.split();
    fill(&mut writing).await;
    client.set_zero_linger().unwrap();
    drop(client);
    timeout(FIRST_BYTES, reading.gone()).await.unwrap();
    timeout(FIRST_BYTES, writing.arrived()).await.unwrap();
}

/// What it has sent is not read yet, which says nothing of its end.
#[tokio::test]
async fn a_service_that_is_gone_is_seen_without_reading() {
    #[cfg(unix)]
    let sockets = tokio::net::UnixStream::pair().map(|(a, b)| (Conn::Link(Box::new(a)), Conn::Link(Box::new(b))));
    #[cfg(unix)]
    let more = [link(), sockets.unwrap()];
    #[cfg(not(unix))]
    let more = [link()];
    for (ours, theirs) in more {
        let ((mut reading, _writing), (peer_reads, mut peer_writes)) = (ours.split(), theirs.split());
        peer_writes.write(b"unread").await.unwrap();
        assert!(timeout(SOON, reading.gone()).await.is_err());
        drop((peer_reads, peer_writes));
        timeout(FIRST_BYTES, reading.gone()).await.unwrap();
        // What it sent is still there.
        let mut buffer = [0; 9];
        assert_eq!(reading.read(&mut buffer).await.unwrap(), 6);
        is_reset(reading.read(&mut buffer).await);
    }
    // After our end it may go, and what it has sent can be all.
    let (ours, theirs) = link();
    let ((mut reading, mut writing), (mut peer_reads, mut peer_writes)) = (ours.split(), theirs.split());
    peer_writes.write(b"all").await.unwrap();
    peer_writes.end().await.unwrap();
    writing.end().await.unwrap();
    assert_eq!(all(&mut peer_reads).await.unwrap(), b"");
    drop((peer_reads, peer_writes));
    assert!(timeout(3 * SOON, reading.gone()).await.is_err());
    assert_eq!(all(&mut reading).await.unwrap(), b"all");
}

#[tokio::test]
async fn services_have_ends_and_resets_on_a_link() {
    let (a, b) = link();
    let ((mut a_reads, mut a_writes), (mut b_reads, mut b_writes)) = (a.split(), b.split());
    let bytes: Vec<u8> = (0..200_000u32).map(|n| (n % 251) as u8).collect();
    let sent = async {
        a_writes.write(&bytes).await.unwrap();
        a_writes.end().await.unwrap();
    };
    let ((), got) = tokio::join!(sent, all(&mut b_reads));
    assert!(got.unwrap() == bytes);
    assert_eq!(b_reads.read(&mut [0; 9]).await.unwrap(), 0, "it stays the end");

    assert!(timeout(SOON, b_reads.gone()).await.is_err());
    b_writes.write(b"part").await.unwrap();
    drop((b_reads, b_writes));
    let mut buffer = [0; 9];
    assert_eq!(a_reads.read(&mut buffer).await.unwrap(), 4);
    is_reset(a_reads.read(&mut buffer).await);

    // The side that has read the end learns that the other is gone.
    let (a, b) = link();
    let ((_a_reads, mut a_writes), (mut b_reads, _b_writes)) = (a.split(), b.split());
    a_writes.end().await.unwrap();
    assert_eq!(b_reads.read(&mut buffer).await.unwrap(), 0);
    drop((_a_reads, a_writes));
    timeout(FIRST_BYTES, b_reads.gone()).await.unwrap();
}

#[tokio::test]
async fn a_link_is_read_as_the_protocol_says() {
    let frames = b"\x01\0\0\x03\0\0\0\x01abc\x03\0\0\0\0\0\0\x01";
    // A read is given up between any two bytes, and nothing is lost.
    let (mut peer, stream) = tokio::io::duplex(64);
    let (mut reading, _writing) = Conn::Link(Box::new(stream)).split();
    let mut got: Vec<u8> = Vec::new();
    for byte in frames {
        let mut buffer = [0; 9];
        tokio::select! {
            biased;
            count = reading.read(&mut buffer) => got.extend(&buffer[..count.unwrap()]),
            () = tokio::task::yield_now() => {}
        }
        peer.write_all(&[*byte]).await.unwrap();
    }
    assert_eq!(reading.read(&mut [0; 9]).await.unwrap(), 0);
    assert_eq!(got, b"abc");

    let cases: [(&str, &[u8]); 8] = [
        ("cut in a header", &frames[..5]),
        ("cut in DATA", &frames[..10]),
        ("cut before END", &frames[..11]),
        ("another number", b"\x01\0\0\x03\0\0\0\x02abc"),
        ("empty DATA", b"\x01\0\0\0\0\0\0\x01"),
        ("DATA of 65537", b"\x01\x01\0\x01\0\0\0\x01"),
        ("END with content", b"\x03\0\0\x01\0\0\0\x01x"),
        ("another kind", b"\x04\0\0\0\0\0\0\x01"),
    ];
    for (what, bytes) in cases {
        let (mut peer, stream) = tokio::io::duplex(64);
        peer.write_all(bytes).await.unwrap();
        drop(peer);
        assert!(all(&mut Conn::Link(Box::new(stream)).split().0).await.is_err(), "{what}");
    }
}

#[tokio::test]
async fn an_http_client_gets_a_failure_answer() {
    let (conn, mut client) = tcp().await;
    let refused = tokio::spawn(conn.refuse(Protocol::Http, Refusal::Busy, 1001));
    assert!(timeout(SOON, client.read(&mut [0])).await.is_err(), "nothing before the request");
    client.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
    let expected = "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\n\
                    Content-Length: 5\r\nRetry-After: 2\r\nCache-Control: no-store\r\nConnection: close\r\n\r\nbusy\n";
    assert_eq!(rest(&mut client).await.unwrap(), expected.as_bytes());
    drop(client);
    timeout(FIRST_BYTES, refused).await.unwrap().unwrap();
    assert!(unavailable(Refusal::Failed, 0).contains("\r\nRetry-After: 1\r\n"));

    // An upload goes on for a while; the answer is not lost by it.
    let (conn, client) = tcp().await;
    tokio::spawn(conn.refuse(Protocol::Http, Refusal::Failed, 1000));
    let (mut read, mut write) = client.into_split();
    let upload = async {
        for _ in 0..100 {
            write.write_all(&[7; 65536]).await.unwrap();
        }
        write.shutdown().await.unwrap();
    };
    let ((), answer) = tokio::join!(upload, rest(&mut read));
    assert!(answer.unwrap().ends_with(b"\r\n\r\nfailed\n"));
}

#[tokio::test]
async fn a_client_that_does_not_ask_or_does_not_stop_is_let_go() {
    let short = Duration::from_millis(200);
    let start = Instant::now();
    let (Conn::Tcp(stream), mut client) = tcp().await else { unreachable!() };
    answer(stream, "text", short, short).await;
    is_reset(rest(&mut client).await);

    let (Conn::Tcp(stream), mut client) = tcp().await else { unreachable!() };
    client.write_all(b"GET").await.unwrap();
    answer(stream, "text", short, short).await;
    assert!(start.elapsed() >= 2 * short && start.elapsed() < FIRST_BYTES);
    assert_eq!(rest(&mut client).await.unwrap(), b"text");

    let (conn, mut client) = tcp().await;
    client.write_all(b"GET").await.unwrap();
    conn.refuse(Protocol::Tcp, Refusal::Failed, 1000).await;
    is_reset(rest(&mut client).await);
}
