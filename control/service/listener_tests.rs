use super::*;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, duplex},
    net::TcpStream,
    time::timeout,
};

const PATIENCE: Duration = Duration::from_secs(20);
const SOON: Duration = Duration::from_millis(100);

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}
async fn accepted(listener: &mut Listener) -> Incoming {
    timeout(PATIENCE, listener.next(Listening::Accept)).await.expect("a connection").unwrap()
}
async fn talks(incoming: Incoming, peer: &mut TcpStream) {
    let Incoming::Client(conn) = incoming else { panic!("of a client") };
    peer.write_all(b"hello").await.unwrap();
    let mut buffer = [0; 5];
    assert_eq!(conn.split().0.read(&mut buffer).await.unwrap(), 5);
}

#[tokio::test]
async fn a_bound_address_and_a_channel() {
    let listen = Listen { ipv6: false, port: free_port() };
    let (sender, receiver) = mpsc::channel(8);
    let mut listener = Listener::bind(Some(listen), receiver).unwrap();
    assert!(!listener.has_waiting());
    assert!(timeout(SOON, listener.next(Listening::Watch)).await.is_err());

    let mut client = TcpStream::connect(address(listen)).await.unwrap();
    assert!(timeout(PATIENCE, listener.next(Listening::Watch)).await.unwrap().is_none());
    assert!(listener.has_waiting());
    assert!(timeout(SOON, listener.next(Listening::Leave)).await.is_err());
    talks(accepted(&mut listener).await, &mut client).await;
    assert!(!listener.has_waiting());

    // From a channel one is taken and held, and not lost by either look.
    let (mut peer, stream) = duplex(64);
    sender.send(Box::new(stream)).await.ok().unwrap();
    assert!(listener.has_waiting() && listener.has_waiting());
    assert!(timeout(PATIENCE, listener.next(Listening::Watch)).await.unwrap().is_none());
    let Incoming::Service(mut stream) = accepted(&mut listener).await else { panic!("of a service") };
    stream.write_all(b"hi").await.unwrap();
    assert_eq!(peer.read(&mut [0; 9]).await.unwrap(), 2);

    // The address is taken for as long as the listener is there.
    assert!(Listener::bind(Some(listen), mpsc::channel(1).1).is_err());
    drop(listener);
    Listener::bind(Some(listen), mpsc::channel(1).1).unwrap();
}

/// The relay of WSL does this with a port that something in a distribution
/// listens at.
#[cfg(windows)]
#[tokio::test]
async fn windows_gives_the_address_to_nobody_else() {
    let listen = Listen { ipv6: false, port: free_port() };
    let mut listener = Listener::bind(Some(listen), mpsc::channel(1).1).unwrap();
    let other = tokio::net::TcpSocket::new_v4().unwrap();
    other.set_reuseaddr(true).unwrap();
    assert!(other.bind(address(listen)).is_err());

    // After connections of which either side was the first to close.
    let mut first = TcpStream::connect(address(listen)).await.unwrap();
    let mut second = TcpStream::connect(address(listen)).await.unwrap();
    talks(accepted(&mut listener).await, &mut first).await;
    let served = accepted(&mut listener).await;
    drop(listener);
    second.shutdown().await.unwrap();
    drop((served, first, second));
    let again = async {
        while Listener::bind(Some(listen), mpsc::channel(1).1).is_err() {
            tokio::time::sleep(SOON).await;
        }
    };
    // `resident::Host::sync` waits for as long.
    timeout(Duration::from_secs(3), again).await.expect("the address is free again");
}

#[tokio::test]
async fn many_come_at_once_and_none_starves() {
    let listen = Listen { ipv6: false, port: free_port() };
    let (sender, receiver) = mpsc::channel(200);
    let mut listener = Listener::bind(Some(listen), receiver).unwrap();
    let mut held = Vec::new();
    for _ in 0..100 {
        held.push(TcpStream::connect(address(listen)).await.unwrap());
        sender.send(Box::new(duplex(1).0)).await.ok().unwrap();
    }
    let mut services = 0;
    for _ in 0..20 {
        services += usize::from(matches!(accepted(&mut listener).await, Incoming::Service(_)));
    }
    assert!((9..=11).contains(&services), "{services} of 20");
    // Without anybody to connect them, services do not end the listener.
    drop(sender);
    for _ in 0..180 {
        accepted(&mut listener).await;
    }
    assert!(!listener.has_waiting());
    assert!(timeout(SOON, listener.next(Listening::Accept)).await.is_err());
}

#[tokio::test]
async fn a_service_without_an_address_has_only_other_services() {
    let (sender, receiver) = mpsc::channel(1);
    let mut listener = Listener::bind(None, receiver).unwrap();
    assert!(timeout(SOON, listener.next(Listening::Accept)).await.is_err());
    sender.send(Box::new(duplex(1).0)).await.ok().unwrap();
    assert!(matches!(accepted(&mut listener).await, Incoming::Service(_)));
}

#[cfg(unix)]
mod of_systemd {
    use super::*;
    use crate::service::store::TestHome;
    use std::os::{
        fd::{AsRawFd, OwnedFd},
        unix::{net::UnixListener, process::CommandExt},
    };

    fn sockets(home: &TestHome) -> (Listen, std::net::TcpListener, UnixListener) {
        let client = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mesh = UnixListener::bind(home.path.join("mesh.sock")).unwrap();
        (Listen { ipv6: false, port: client.local_addr().unwrap().port() }, client, mesh)
    }

    /// Requirement 17.3: a connection that waits while one run ends is the next
    /// one's.
    #[tokio::test]
    async fn waiting_stays_in_the_queue() {
        let home = TestHome::new("l-wait");
        let (listen, client, mesh) = sockets(&home);
        // As systemd does: it keeps the sockets, and each run gets its own copy.
        let run = || {
            let copies = vec![mesh.try_clone().unwrap().into(), client.try_clone().unwrap().into()];
            Listener::from_sockets(copies).unwrap()
        };
        let mut first = run();
        assert!(timeout(SOON, first.next(Listening::Watch)).await.is_err());
        assert!(!first.has_waiting());
        let mut peer = TcpStream::connect(address(listen)).await.unwrap();
        for _ in 0..3 {
            assert!(timeout(PATIENCE, first.next(Listening::Watch)).await.unwrap().is_none());
            assert!(first.has_waiting());
        }
        drop(first);
        let mut second = run();
        assert!(second.has_waiting());
        talks(accepted(&mut second).await, &mut peer).await;
        assert!(!second.has_waiting());

        let mut service = tokio::net::UnixStream::connect(home.path.join("mesh.sock")).await.unwrap();
        assert!(timeout(PATIENCE, second.next(Listening::Watch)).await.unwrap().is_none());
        drop(second);
        let mut third = run();
        let Incoming::Service(mut stream) = accepted(&mut third).await else { panic!("of a service") };
        stream.write_all(b"hi").await.unwrap();
        assert_eq!(service.read(&mut [0; 9]).await.unwrap(), 2);
    }

    #[tokio::test]
    async fn sockets_that_are_not_those_of_the_definition() {
        let home = TestHome::new("l-def");
        let (listen, client, mesh) = sockets(&home);
        let client = || OwnedFd::from(client.try_clone().unwrap());
        let mesh = || OwnedFd::from(mesh.try_clone().unwrap());
        let why = |listen, sockets| {
            let listener = Listener::from_sockets(sockets).map_err(|error| error.to_string());
            listener.and_then(|listener| listener.is_for(listen).map_err(|error| error.to_string())).err()
        };
        assert_eq!(why(Some(listen), vec![client(), mesh()]), None);
        assert_eq!(why(None, vec![mesh()]), None);

        let given = address(listen);
        let other = Listen { port: 1, ..listen };
        let differs = |given: &str, asked: &str| {
            Some(format!("the address of systemd is {given}, that of the service {asked}"))
        };
        assert_eq!(why(Some(other), vec![client(), mesh()]), differs(&given.to_string(), "127.0.0.1:1"));
        assert_eq!(why(None, vec![client(), mesh()]), differs(&given.to_string(), "none"));
        assert_eq!(why(Some(listen), vec![mesh()]), differs("none", &given.to_string()));
        assert_eq!(why(Some(listen), vec![client()]).unwrap(), "systemd gave no socket for other services");
        assert_eq!(why(None, vec![mesh(), mesh()]).unwrap(), "systemd gave two sockets of one kind");
        let useless = "systemd gave a socket that takes no connections";
        let datagram = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        assert_eq!(why(None, vec![mesh(), datagram.into()]).unwrap(), useless);
        #[cfg(target_os = "linux")]
        {
            let connected = std::os::unix::net::UnixStream::pair().unwrap().0;
            assert_eq!(why(None, vec![connected.into()]).unwrap(), useless);
        }
        let file = std::fs::File::open("/dev/null").unwrap();
        assert!(why(None, vec![mesh(), file.into()]).is_some());
        assert!(Listener::inherited().is_err(), "nobody gave this process anything");
    }

    /// Only as the child of the next test.
    #[test]
    #[ignore = "a part of a_process_of_systemd"]
    fn child() {
        let Ok(port) = std::env::var("HAMN_LISTENER_TEST_PORT") else { return };
        let listen = Listen { ipv6: false, port: port.parse().unwrap() };
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let mut listener = Listener::inherited().unwrap();
            listener.is_for(Some(listen)).unwrap();
            for fd in [3, 4] {
                // SAFETY: asks for the flags of an open descriptor.
                assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
            }
            // No descriptor is left: the client waits until there is one. macOS
            // loses a connection that it has no descriptor for.
            #[cfg(target_os = "linux")]
            {
                let limit = libc::rlimit { rlim_cur: 64, rlim_max: 64 };
                // SAFETY: a valid structure; only this process is concerned.
                assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) }, 0);
                let mut files = Vec::new();
                while let Ok(file) = std::fs::File::open("/dev/null") {
                    files.push(file);
                }
                assert!(timeout(3 * AGAIN, listener.next(Listening::Accept)).await.is_err());
                files.truncate(files.len() - 2);
            }
            let Incoming::Client(conn) = accepted(&mut listener).await else { panic!("of a client") };
            let mut writing = conn.split().1;
            writing.write(b"served").await.unwrap();
            writing.end().await.unwrap();
        });
    }
    #[test]
    fn a_process_of_systemd() {
        let home = TestHome::new("l-proc");
        let (listen, client, mesh) = sockets(&home);
        let mut peer = std::net::TcpStream::connect(address(listen)).unwrap();
        peer.set_read_timeout(Some(PATIENCE)).unwrap();
        let mut command = std::process::Command::new("/bin/sh");
        command
            // systemd sets the number between fork and exec.
            .args(["-c", "LISTEN_PID=$$ exec \"$0\" \"$@\""])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "service::listener::tests::of_systemd::child", "--ignored"])
            .envs([("LISTEN_FDS", "2"), ("HAMN_LISTENER_TEST_PORT", &listen.port.to_string())]);
        let (client, mesh) = (client.as_raw_fd(), mesh.as_raw_fd());
        // SAFETY: only calls that are allowed between fork and exec. The copies
        // above 9 keep the first dup2 from closing the other socket.
        unsafe {
            command.pre_exec(move || {
                let (client, mesh) = (libc::fcntl(client, libc::F_DUPFD, 10), libc::fcntl(mesh, libc::F_DUPFD, 10));
                let done = client >= 0 && mesh >= 0 && libc::dup2(client, 3) == 3 && libc::dup2(mesh, 4) == 4;
                libc::close(client);
                libc::close(mesh);
                if done { Ok(()) } else { Err(io::Error::last_os_error()) }
            });
        }
        let output = command.output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success() && text.contains("1 passed"), "{text}");
        let mut answer = String::new();
        std::io::Read::read_to_string(&mut peer, &mut answer).unwrap();
        assert_eq!(answer, "served");
    }
}
