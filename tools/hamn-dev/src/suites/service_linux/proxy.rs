//! A socket before the one of the engine, to stop at an exact request: whatever
//! Hamn does at that moment, it waits, and can be killed there.
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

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
impl Hold {
    /// The first line of the request, or `None` when `is_over` before it came.
    pub fn reached(&self, mut is_over: impl FnMut() -> bool) -> Option<String> {
        loop {
            // The order matters: it can come while `is_over` is asked.
            let over = is_over();
            match self.reached.recv_timeout(Duration::from_millis(if over { 200 } else { 20 })) {
                Ok(line) => return Some(line),
                Err(_) if over => return None,
                Err(_) => {}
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
}

impl Proxy {
    pub fn new(socket: &Path, engine: &Path) -> Self {
        let listener = UnixListener::bind(socket).unwrap_or_else(|error| panic!("{}: {error}", socket.display()));
        let (seen, engine) = (Arc::new(Mutex::new(Seen::default())), Arc::new(Mutex::new(engine.to_owned())));
        let (shared, target) = (seen.clone(), engine.clone());
        std::thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let (seen, engine) = (shared.clone(), target.lock().unwrap().clone());
                std::thread::spawn(move || {
                    // Either side went away, which is what the other one sees.
                    let _ = pass(client, &engine, &seen);
                });
            }
        });
        Self { socket: socket.to_owned(), engine, seen }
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
        // The thread that listens stays until this process ends; nobody finds it.
        let _ = std::fs::remove_file(&self.socket);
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

#[cfg(test)]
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
