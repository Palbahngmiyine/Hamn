use super::*;
use crate::service::store::TestHome;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, duplex};

fn home(label: &str) -> (TestHome, Arc<Store>) {
    let home = TestHome::new(label);
    home.add("web", &format!("{}connects: [db]\n", TestHome::CONFIG));
    home.add("db", TestHome::CONFIG);
    let store = home.store.clone();
    (home, store)
}
/// A mesh of channels with a listener for `db`.
fn channels(store: &Arc<Store>, room: usize) -> (Mesh, mpsc::Receiver<Box<dyn Stream>>) {
    let (sender, receiver) = mpsc::channel(room);
    let queues = Queues::from([("db".to_owned(), sender)]);
    (Mesh::Channels(store.clone(), Arc::new(Mutex::new(queues))), receiver)
}
async fn rest(mut stream: impl AsyncRead + Unpin) -> String {
    let mut text = String::new();
    stream.read_to_string(&mut text).await.unwrap();
    text
}
async fn say(line: &str, stream: &mut (impl AsyncWrite + Unpin)) {
    stream.write_all(line.as_bytes()).await.unwrap();
}
fn pair() -> (DuplexStream, Box<dyn Stream>) {
    let (peer, stream) = duplex(4096);
    (peer, Box::new(stream))
}

#[tokio::test]
async fn only_a_service_that_names_this_one_may_connect() {
    let (_home, store) = home("m-may");
    let (mut peer, stream) = pair();
    // Bytes that follow the line at once belong to the connection.
    say("{\"from\":\"web\"}\n\x01\0\0\x02\0\0\0\x01hi", &mut peer).await;
    let asked = asked(&store, "db", stream).await.unwrap();
    assert_eq!(asked.from, "web");
    let (mut reading, _writing) = asked.accept().await.unwrap().split();
    let mut buffer = [0; 9];
    assert_eq!(reading.read(&mut buffer).await.unwrap(), 2);
    assert_eq!(&buffer[..2], b"hi");
    drop((reading, _writing));
    assert_eq!(rest(peer).await, "{\"ok\":true}\n");

    let long = format!("{{\"from\":\"{}\"}}\n", "w".repeat(600));
    for (line, me) in [
        ("{\"from\":\"web\"}\n", "api"),
        ("{\"from\":\"db\"}\n", "db"),
        ("{\"from\":\"nobody\"}\n", "db"),
        ("{\"from\":\"../web\"}\n", "db"),
        ("{\"from\":\"\"}\n", "db"),
        ("{ \"from\": \"web\" }\n", "db"),
        ("{\"from\":\"web\"}\r\n", "db"),
        ("GET / HTTP/1.1\n", "db"),
        ("\n", "db"),
        (&long, "db"),
    ] {
        let (mut peer, stream) = pair();
        say(line, &mut peer).await;
        assert!(super::asked(&store, me, stream).await.is_none(), "{line}");
        assert_eq!(rest(peer).await, "{\"ok\":false,\"reason\":\"notAllowed\"}\n", "{line}");
    }
    // A definition that cannot be read is no refusal of its owner.
    std::fs::write(store.service("web").unwrap().dir().join("config.yaml"), "kind: [").unwrap();
    let (mut peer, stream) = pair();
    say("{\"from\":\"web\"}\n", &mut peer).await;
    assert!(super::asked(&store, "db", stream).await.is_none());
    assert_eq!(rest(peer).await, "{\"ok\":false,\"reason\":\"failed\"}\n");
}

#[tokio::test(start_paused = true)]
async fn a_caller_that_says_nothing_is_refused_after_5_seconds() {
    let (_home, store) = home("m-line");
    let (mut peer, stream) = pair();
    say("{\"from\":\"web\"", &mut peer).await;
    let start = tokio::time::Instant::now();
    assert!(asked(&store, "db", stream).await.is_none());
    assert_eq!(start.elapsed().as_secs(), 5);
    assert_eq!(rest(peer).await, "{\"ok\":false,\"reason\":\"notAllowed\"}\n");
    // One that goes away gets nothing.
    let (peer, stream) = pair();
    drop(peer);
    assert!(asked(&store, "db", stream).await.is_none());
}

#[tokio::test]
async fn the_answer_of_a_target_decides() {
    let (_home, store) = home("m-dial");
    let (mesh, mut queue) = channels(&store, 1);
    for (answer, expected) in [
        ("{\"ok\":true}\n", None),
        ("{\"ok\":false,\"reason\":\"notAllowed\"}\n", Some(Refusal::NotAllowed)),
        ("{\"ok\":false,\"reason\":\"stopped\"}\n", Some(Refusal::Stopped)),
        ("{\"ok\":false,\"reason\":\"refused\"}\n", Some(Refusal::Refused)),
        ("{\"ok\":false,\"reason\":\"failed\"}\n", Some(Refusal::Failed)),
        ("{\"ok\":false,\"reason\":\"busy\"}\n", Some(Refusal::Busy)),
        ("{\"ok\":false,\"reason\":\"other\"}\n", Some(Refusal::Failed)),
        ("{\"ok\": true}\n", Some(Refusal::Failed)),
        ("{\"ok\":true}", Some(Refusal::Failed)),
        ("", Some(Refusal::Failed)),
    ] {
        let target = async {
            let mut stream = queue.recv().await.unwrap();
            assert_eq!(read_line(&mut stream).await.unwrap(), "{\"from\":\"web\"}");
            say(answer, &mut stream).await;
        };
        let (dialed, ()) = tokio::join!(mesh.dial("web", "db"), target);
        assert_eq!(dialed.err(), expected, "{answer}");
    }
    assert_eq!(mesh.dial("web", "cache-db").await.err(), Some(Refusal::Stopped));
    drop(queue);
    assert_eq!(mesh.dial("web", "db").await.err(), Some(Refusal::Stopped));
}

#[tokio::test(start_paused = true)]
async fn a_dial_has_its_limits_and_can_be_given_up() {
    let (_home, store) = home("m-full");
    let (mesh, mut queue) = channels(&store, 1);
    let start = tokio::time::Instant::now();
    // Given up while the target wakes: the target learns it.
    assert!(timeout(Duration::from_secs(60), mesh.dial("web", "db")).await.is_err());
    // The queue is full with that one.
    assert_eq!(mesh.dial("web", "db").await.err(), Some(Refusal::Busy));
    assert_eq!(start.elapsed().as_secs(), 65);
    assert_eq!(rest(queue.recv().await.unwrap()).await, "{\"from\":\"web\"}\n");

    let start = tokio::time::Instant::now();
    assert_eq!(mesh.dial("web", "db").await.err(), Some(Refusal::Failed));
    assert_eq!(start.elapsed(), ANSWER);
}

#[cfg(unix)]
#[tokio::test]
async fn a_target_is_reached_by_its_socket() {
    let (_home, store) = home("m-sock");
    let mesh = Mesh::Sockets(store.clone());
    let path = store.service("db").unwrap().dir().join("mesh.sock");
    assert_eq!(mesh.dial("web", "db").await.err(), Some(Refusal::Stopped), "no socket");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let target = async {
        let (stream, _) = listener.accept().await.unwrap();
        asked(&store, "db", Box::new(stream)).await.unwrap().accept().await.unwrap()
    };
    let (dialed, accepted) = tokio::join!(mesh.dial("web", "db"), target);
    let ((mut reading, _), (_, mut writing)) = (dialed.unwrap().split(), accepted.split());
    writing.write(b"hello").await.unwrap();
    let mut buffer = [0; 9];
    assert_eq!(reading.read(&mut buffer).await.unwrap(), 5);
    drop(listener);
    assert_eq!(mesh.dial("web", "db").await.err(), Some(Refusal::Stopped), "nobody listens");
}

/// Linux makes a caller wait while the backlog is full; macOS refuses it.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_full_backlog_is_tried_again() {
    use std::os::{fd::AsRawFd, unix::net::UnixListener};
    let (_home, store) = home("m-back");
    let mesh = Mesh::Sockets(store.clone());
    let listener = UnixListener::bind(store.service("db").unwrap().dir().join("mesh.sock")).unwrap();
    // SAFETY: an open socket; a second listen only changes the backlog.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
    let first = mesh.reach("db").await.unwrap();
    let start = std::time::Instant::now();
    assert_eq!(mesh.reach("db").await.err(), Some(Refusal::Busy));
    assert!(start.elapsed() >= FULL);
    let accept = async {
        sleep(Duration::from_millis(200)).await;
        listener.accept().unwrap()
    };
    let (reached, _accepted) = tokio::join!(mesh.reach("db"), accept);
    assert!(reached.is_ok());
    drop(first);
}
