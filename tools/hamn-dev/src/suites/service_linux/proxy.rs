//! A socket before the one of the engine, to stop at an exact request: whatever
//! Hamn does at that moment, it waits, and can be killed there.
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Where a request is held.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum At {
    /// The engine has not got it.
    Request,
    /// The engine has done it, and Hamn does not know.
    Answer,
}

/// One request that waits until this is dropped.
pub struct Hold {
    reached: Receiver<String>,
    _release: SyncSender<()>,
}
/// Longer than any command or client that a scenario waits for.
const REACHED: Duration = Duration::from_secs(300);
impl Hold {
    /// The first line of the request, or `None` when `is_over` before it came.
    pub fn reached(&self, is_over: impl FnMut() -> bool) -> Option<String> {
        self.reached_within(REACHED, is_over)
    }
    fn reached_within(&self, limit: Duration, mut is_over: impl FnMut() -> bool) -> Option<String> {
        let began = Instant::now();
        loop {
            // The order matters: it can come while `is_over` is asked.
            let over = is_over();
            match self.reached.recv_timeout(Duration::from_millis(if over { 200 } else { 20 })) {
                Ok(line) => return Some(line),
                Err(_) if over => return None,
                Err(RecvTimeoutError::Timeout) => assert!(began.elapsed() < limit, "no request to hold in {limit:?}"),
                Err(RecvTimeoutError::Disconnected) => panic!("the proxy of this request is gone"),
            }
        }
    }
}

struct Wanted {
    /// Matching requests until it is the one.
    left: usize,
    at: At,
    has: String,
    reached: SyncSender<String>,
    release: Receiver<()>,
}

#[derive(Default)]
struct Seen {
    lines: Vec<String>,
    wanted: Vec<Wanted>,
}

pub struct Proxy {
    socket: PathBuf,
    /// Where each new connection goes.
    engine: Arc<Mutex<PathBuf>>,
    seen: Arc<Mutex<Seen>>,
    /// The thread that listens ends when this is closed.
    _open: UnixStream,
}

impl Proxy {
    pub fn new(socket: &Path, engine: &Path) -> Self {
        let listener = UnixListener::bind(socket).unwrap_or_else(|error| panic!("{}: {error}", socket.display()));
        let (seen, engine) = (Arc::new(Mutex::new(Seen::default())), Arc::new(Mutex::new(engine.to_owned())));
        let (shared, target) = (seen.clone(), engine.clone());
        let (open, closed) = UnixStream::pair().expect("two ends");
        std::thread::spawn(move || {
            while let Some(client) = next(&listener, &closed) {
                let (seen, engine) = (shared.clone(), target.lock().unwrap().clone());
                std::thread::spawn(move || {
                    // Either side went away, which is what the other one sees.
                    let _ = pass(client, &engine, &seen);
                });
            }
        });
        Self { socket: socket.to_owned(), engine, seen, _open: open }
    }
    /// From now on another engine answers here.
    pub fn turn_to(&self, engine: &Path) {
        *self.engine.lock().unwrap() = engine.to_owned();
    }
    /// The `nth` request from now on whose first line has `has`.
    pub fn hold(&self, nth: usize, at: At, has: &str) -> Hold {
        let ((reached, is_reached), (release, is_released)) = (mpsc::sync_channel(1), mpsc::sync_channel(0));
        let wanted = Wanted { left: nth, at, has: has.to_owned(), reached, release: is_released };
        self.seen.lock().unwrap().wanted.push(wanted);
        Hold { reached: is_reached, _release: release }
    }
    /// The first lines of the last requests.
    pub fn last(&self, count: usize) -> Vec<String> {
        let lines = &self.seen.lock().unwrap().lines;
        lines[lines.len().saturating_sub(count)..].to_vec()
    }
}
impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.socket);
    }
}

/// The next client, or `None` once the other end of `closed` is gone.
fn next(listener: &UnixListener, closed: &UnixStream) -> Option<UnixStream> {
    loop {
        let mut both = [listener.as_raw_fd(), closed.as_raw_fd()].map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 });
        // SAFETY: the array outlives the call, and both descriptors are open.
        if unsafe { libc::poll(both.as_mut_ptr(), both.len() as libc::nfds_t, -1) } < 1 {
            continue;
        }
        if both[1].revents != 0 {
            return None;
        }
        if let Ok((client, _)) = listener.accept() {
            return Some(client);
        }
    }
}
fn pass(mut client: UnixStream, engine: &Path, seen: &Mutex<Seen>) -> io::Result<()> {
    let request = request(&mut client)?;
    let line = String::from_utf8_lossy(&request).lines().next().unwrap_or_default().to_owned();
    let mut held = note(&mut seen.lock().unwrap(), line);
    let wait = |held: Option<(String, Wanted)>| {
        if let Some((line, wanted)) = held {
            let _ = wanted.reached.send(line);
            let _ = wanted.release.recv();
        }
    };
    if held.as_ref().is_some_and(|(_, wanted)| wanted.at == At::Request) {
        wait(held.take());
    }
    let mut stream = UnixStream::connect(engine)?;
    stream.write_all(&request)?;
    if held.is_some() {
        let mut first = vec![0; 65536];
        let count = stream.read(&mut first)?;
        wait(held.take());
        client.write_all(&first[..count])?;
    }
    let (from_client, to_engine) = (client.try_clone()?, stream.try_clone()?);
    let there = std::thread::spawn(move || copy(from_client, to_engine));
    copy(stream, client);
    let _ = there.join();
    Ok(())
}
/// Counts it, and gives the one that waits for it.
fn note(seen: &mut Seen, line: String) -> Option<(String, Wanted)> {
    let mut index = None;
    for (at, wanted) in seen.wanted.iter_mut().enumerate().filter(|(_, wanted)| line.contains(&wanted.has)) {
        wanted.left = wanted.left.saturating_sub(1);
        if wanted.left == 0 && index.is_none() {
            index = Some(at);
        }
    }
    let wanted = index.map(|at| (line.clone(), seen.wanted.remove(at)));
    seen.lines.push(line);
    wanted
}
/// The head and as much of the body as it declares.
fn request(client: &mut UnixStream) -> io::Result<Vec<u8>> {
    let (mut request, mut buffer) = (Vec::new(), vec![0; 65536]);
    loop {
        if let Some(head) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&request[..head]).to_lowercase();
            let length = text.lines().find_map(|line| line.strip_prefix("content-length:")?.trim().parse().ok());
            if request.len() >= head + 4 + length.unwrap_or(0) {
                return Ok(request);
            }
        }
        match client.read(&mut buffer)? {
            0 => return Err(io::ErrorKind::UnexpectedEof.into()),
            count => request.extend_from_slice(&buffer[..count]),
        }
    }
}
/// Until its end, which is passed on as a half close.
fn copy(mut from: UnixStream, mut to: UnixStream) {
    let _ = io::copy(&mut from, &mut to);
    let _ = to.shutdown(Shutdown::Write);
    // Nobody takes it any more: whoever sends learns it with the next write.
    let _ = from.shutdown(Shutdown::Read);
}

// Only where the suite runs. On macOS one of these tests hung now and then with
// its engine waiting for the end that a half close sends. A program that only
// half closes Unix sockets there saw `shutdown` succeed and, in some rounds, no
// end on the other side within 3 s; it is not known whether one comes later.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::support::tmp::TempDir;
    use std::thread::JoinHandle;

    /// An engine that notes each request before it answers it with the same.
    fn between(directory: &TempDir) -> (Proxy, Arc<Mutex<Vec<String>>>, PathBuf) {
        let (engine, socket) = (directory.path().join("engine"), directory.path().join("proxy"));
        let listener = UnixListener::bind(&engine).unwrap();
        let done = Arc::new(Mutex::new(Vec::new()));
        let noted = done.clone();
        std::thread::spawn(move || {
            for mut client in listener.incoming().flatten() {
                let noted = noted.clone();
                std::thread::spawn(move || {
                    let request = request(&mut client).unwrap();
                    noted.lock().unwrap().push(String::from_utf8_lossy(&request).lines().next().unwrap().to_owned());
                    client.write_all(&request).unwrap();
                    // After its half close a client still gets what it sent.
                    let mut rest = Vec::new();
                    client.read_to_end(&mut rest).unwrap();
                    client.write_all(&rest).unwrap();
                });
            }
        });
        (Proxy::new(&socket, &engine), done, socket)
    }
    fn ask(socket: &Path, text: &str) -> JoinHandle<String> {
        let (mut stream, text) = (UnixStream::connect(socket).unwrap(), text.to_owned());
        std::thread::spawn(move || {
            stream.write_all(text.as_bytes()).unwrap();
            stream.shutdown(Shutdown::Write).unwrap();
            let mut answer = String::new();
            stream.read_to_string(&mut answer).unwrap();
            answer
        })
    }

    #[test]
    fn a_request_with_its_body_and_all_that_follows_is_passed_on() {
        let directory = TempDir::new("hamn-proxy-");
        let (proxy, _, socket) = between(&directory);
        let text = "POST /a HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc and what an attachment sends";
        assert_eq!(ask(&socket, text).join().unwrap(), text);
        assert_eq!(proxy.last(5), ["POST /a HTTP/1.1"]);
    }

    #[test]
    fn another_engine_answers_after_a_turn() {
        let directories = [TempDir::new("hamn-proxy-"), TempDir::new("hamn-proxy-")];
        let [(proxy, first, socket), (_, second, _)] = [between(&directories[0]), between(&directories[1])];
        let get = || ask(&socket, "GET /a HTTP/1.1\r\n\r\n").join().unwrap();
        get();
        proxy.turn_to(&directories[1].path().join("engine"));
        get();
        proxy.turn_to(&directories[0].path().join("engine"));
        get();
        assert_eq!((first.lock().unwrap().len(), second.lock().unwrap().len()), (2, 1));
    }

    #[test]
    fn a_request_that_never_comes_is_a_failure() {
        let directory = TempDir::new("hamn-proxy-");
        let (proxy, _, _) = between(&directory);
        let failure = |hold: Hold| {
            let (sender, failed) = mpsc::channel();
            std::thread::spawn(move || {
                let reached = || hold.reached_within(Duration::from_millis(100), || false);
                let _ = sender.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(reached)).is_err());
            });
            failed.recv_timeout(Duration::from_secs(20)).expect("it still waits")
        };
        assert!(failure(proxy.hold(1, At::Request, "/a")));
        let hold = proxy.hold(1, At::Request, "/a");
        proxy.seen.lock().unwrap().wanted.clear();
        assert!(failure(hold));
    }

    #[test]
    fn nobody_listens_after_a_proxy() {
        let directory = TempDir::new("hamn-proxy-");
        let (proxy, _, socket) = between(&directory);
        // Another name, which is there when the first one is removed.
        let name = directory.path().join("name");
        std::fs::rename(&socket, &name).unwrap();
        UnixStream::connect(&name).unwrap();
        drop(proxy);
        let began = Instant::now();
        while UnixStream::connect(&name).is_ok() {
            assert!(began.elapsed().as_secs() < 20, "it still listens");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn exactly_the_wanted_request_waits_on_the_wanted_side_of_the_engine() {
        let directory = TempDir::new("hamn-proxy-");
        let (proxy, done, socket) = between(&directory);
        let get = |path: &str| ask(&socket, &format!("GET {path} HTTP/1.1\r\n\r\n"));
        for (at, done_while_held) in [(At::Request, 1), (At::Answer, 2)] {
            done.lock().unwrap().clear();
            let hold = proxy.hold(2, at, "/a");
            get("/a1").join().unwrap();
            assert_eq!(hold.reached(|| true), None);
            let held = get("/a2");
            assert_eq!(hold.reached(|| held.is_finished()).as_deref(), Some("GET /a2 HTTP/1.1"));
            assert_eq!(done.lock().unwrap().len(), done_while_held);
            // Others pass, also a third that matches.
            get("/b").join().unwrap();
            get("/a3").join().unwrap();
            assert!(!held.is_finished());
            drop(hold);
            assert!(held.join().unwrap().starts_with("GET /a2"));
        }
    }
}
