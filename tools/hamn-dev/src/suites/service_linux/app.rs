//! The service of these scenarios, and its image. This executable runs in the
//! container, with the libraries of the computer that it was started on, so the
//! suite needs no compiler, no base image and no download.
use super::engine::Engine;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

pub const FIXTURE: &str = "service-linux-app";
const PROGRAM: &str = "/app";
/// Of `/print`, with the end of the line.
pub const LINE: usize = 64;
/// What `chatty` prints when it is told to stop: more than any pipe on the way
/// holds.
const FAREWELL: usize = 2 << 20;

/// A variable of the environment.
pub const ENDS: &str = "LX_ENDS";

/// `spec.command`. The modes, each with a port but `exit`, `tell` and `never`:
/// `serve`; `once`, which ends with 4 from its second start on; `gap`, which ends
/// with 5 at its second start only; `front`, which
/// needs the service `db` before it opens its port and writes `bye` to it after
/// SIGTERM; `stubborn`, which ignores SIGTERM; `chatty`, which prints much after one; `exit CODE`;
/// `tell NAME`, which prints this variable of its environment and ends with 6;
/// `never`, which opens no port. A number after the port: for so many seconds it
/// does nothing first. With `ENDS` in its environment it ends with that code.
pub fn command(mode: &[&str]) -> Vec<String> {
    [PROGRAM].iter().chain(mode).map(|word| word.to_string()).collect()
}

/// Loads the image under `tag` and gives its ID.
pub fn load(engine: &Engine, tag: &str) -> String {
    load_with(engine, tag, "")
}
/// `lines`: of a Dockerfile, in the form of a query.
pub fn load_with(engine: &Engine, tag: &str, lines: &str) -> String {
    let program = std::env::current_exe().expect("this program");
    let output = Command::new("ldd").arg(&program).output().expect("run ldd");
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    // `libc.so.6 => /lib/libc.so.6 (0x...)`, and the loader without an arrow.
    let libraries = text.lines().filter_map(|line| line.split_whitespace().find(|word| word.starts_with('/')));
    let mut archive = tar::Builder::new(Vec::new());
    let mut add = |path: &Path, name: &str| {
        let bytes = fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o755);
        header.set_size(bytes.len() as u64);
        archive.append_data(&mut header, name, &bytes[..]).expect("write to memory");
    };
    add(&program, &PROGRAM[1..]);
    for library in libraries {
        add(Path::new(library), &library[1..]);
    }
    let archive = archive.into_inner().expect("write to memory");
    let (name, version) = tag.split_once(':').expect("a tag with a version");
    let environment = format!("ENV%20HAMN_DEV_FIXTURE%3D{FIXTURE}");
    let path = format!("/images/create?fromSrc=-&repo={name}&tag={version}&changes={environment}{lines}");
    let (status, answer) = engine.send("POST", &path, "application/x-tar", &archive);
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&answer));
    let image = engine.get(&format!("/images/{tag}/json")).expect("the image that was just loaded");
    image["Id"].as_str().expect("an ID").to_owned()
}
/// Whether an image, as the engine describes it, is one that `load_with` made.
pub fn is_ours(image: &serde_json::Value) -> bool {
    let environment = image["Config"]["Env"].as_array().into_iter().flatten();
    environment.filter_map(|entry| entry.as_str()?.strip_prefix("HAMN_DEV_FIXTURE=")).any(|name| name == FIXTURE)
}

/// Requests that have no whole answer yet.
static OPEN: AtomicUsize = AtomicUsize::new(0);

/// Every request is a GET of its own connection:
/// `/` says at which start of the container it is answered, `/wait/S` the same
/// after S seconds; `/big/N` has N bytes; `/print/N` writes N bytes to standard
/// output first; `/keep/WORD` writes to the root disk and `/kept` reads it,
/// `/store/WORD` and `/stored` do the same below `/data`; `/env/NAME` has this
/// variable;
/// `/use/N` keeps N MiB of memory from then on;
/// `/ask/PATH` has what `db` answers to `/PATH`.
pub fn main(_: &str, arguments: &[String]) -> ExitCode {
    let mode = arguments.first().map_or("", String::as_str);
    let number = || arguments.get(1).and_then(|text| text.parse::<u16>().ok()).expect("a number");
    match mode {
        "exit" => {
            println!("ends with {}", number());
            return ExitCode::from(number() as u8);
        }
        "tell" => {
            println!("its value: {}", arguments.get(1).and_then(|name| std::env::var(name).ok()).expect("a variable"));
            return ExitCode::from(6);
        }
        "never" => {
            println!("opens no port");
            loop {
                std::thread::park();
            }
        }
        _ => {}
    }
    let mut starts = OpenOptions::new().append(true).create(true).open("/starts").expect("open /starts");
    starts.write_all(b"x").expect("write /starts");
    let start = starts.metadata().expect("read /starts").size();
    if mode == "once" && start > 1 {
        println!("ends at start {start}");
        return ExitCode::from(4);
    }
    if mode == "gap" && start == 2 {
        println!("ends at start 2");
        return ExitCode::from(5);
    }
    if let Ok(code) = std::env::var(ENDS) {
        println!("ends at start {start}, as {ENDS} says");
        return ExitCode::from(code.parse::<u8>().expect("a code"));
    }
    if let Some(seconds) = arguments.get(2) {
        println!("waits {seconds} s first");
        std::thread::sleep(Duration::from_secs(seconds.parse().expect("a number")));
    }
    if mode == "front" {
        println!("db answers {}", of_db("").expect("an answer of db"));
    }
    on_term(mode.to_owned());
    let listener = TcpListener::bind(("0.0.0.0", number())).expect("open the port");
    println!("listening, start {start}");
    for client in listener.incoming().flatten() {
        OPEN.fetch_add(1, Ordering::SeqCst);
        std::thread::spawn(move || {
            // The client went away.
            let _ = answer(client, start);
            OPEN.fetch_sub(1, Ordering::SeqCst);
        });
    }
    ExitCode::SUCCESS
}

/// Answers what is open and then ends, as a service should.
fn on_term(mode: String) {
    // SAFETY: a zeroed set is valid memory for sigemptyset, and the mask is
    // changed before there is another thread, so that all of them inherit it.
    let mask = unsafe {
        let mut mask: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut mask);
        libc::sigaddset(&mut mask, libc::SIGTERM);
        libc::sigaddset(&mut mask, libc::SIGQUIT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &mask, std::ptr::null_mut());
        mask
    };
    std::thread::spawn(move || {
        loop {
            let mut signal = 0;
            // SAFETY: both point to local values.
            unsafe { libc::sigwait(&mask, &mut signal) };
            if signal != libc::SIGTERM {
                println!("told to end by signal {signal}");
            }
            if mode == "stubborn" {
                println!("ignores SIGTERM");
                continue;
            }
            if mode == "front" {
                println!("db answers {:?} to the last request", of_db("keep/bye"));
            }
            if mode == "chatty" {
                print(FAREWELL).expect("print");
            }
            while OPEN.load(Ordering::SeqCst) > 0 {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::process::exit(0);
        }
    });
}

fn of_db(path: &str) -> io::Result<String> {
    let mut stream = TcpStream::connect(("db", 80))?;
    write!(stream, "GET /{path} HTTP/1.1\r\nHost: db\r\n\r\n")?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    let body = answer.strip_prefix("HTTP/1.1 200 ").and_then(|answer| answer.split_once("\r\n\r\n"));
    body.map(|(_, body)| body.to_owned()).ok_or_else(|| io::Error::other(answer))
}

fn answer(mut client: TcpStream, start: u64) -> io::Result<()> {
    let mut head = BufReader::new(client.try_clone()?);
    let mut request = String::new();
    head.read_line(&mut request)?;
    let mut line = String::new();
    while head.read_line(&mut line)? > 2 {
        line.clear();
    }
    let path = request.split(' ').nth(1).unwrap_or("/");
    let (name, value) = path[1..].split_once('/').unwrap_or((&path[1..], ""));
    let count = || value.parse::<usize>().unwrap_or(0);
    let mut body = format!("start {start}");
    match name {
        "wait" => std::thread::sleep(Duration::from_secs(count() as u64)),
        "print" => print(count())?,
        "keep" => append("/kept", value)?,
        "store" => append("/data/kept", value)?,
        "use" => std::mem::forget(vec![1_u8; count() << 20]),
        "ask" => body = of_db(value)?,
        "env" => body = std::env::var(value).unwrap_or_default(),
        "kept" => body = fs::read_to_string("/kept")?,
        "stored" => body = fs::read_to_string("/data/kept")?,
        _ => {}
    }
    let size = if name == "big" { count() } else { body.len() };
    write!(client, "HTTP/1.1 200 OK\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n")?;
    if name == "big" {
        io::copy(&mut io::repeat(b'.').take(size as u64), &mut client)?;
    } else {
        client.write_all(body.as_bytes())?;
    }
    client.shutdown(Shutdown::Write)?;
    // Closing with unread input would reset the connection.
    io::copy(&mut head, &mut io::sink()).map(drop)
}

fn append(path: &str, word: &str) -> io::Result<()> {
    OpenOptions::new().append(true).create(true).open(path)?.write_all(word.as_bytes())
}

/// Numbered lines, so that a missing one is seen.
fn print(bytes: usize) -> io::Result<()> {
    let mut out = io::BufWriter::with_capacity(LINE * 1024, io::stdout().lock());
    for number in 1..=bytes / LINE {
        writeln!(out, "{number:0width$}", width = LINE - 1)?;
    }
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_image_of_the_user_is_none_of_a_suite() {
        assert!(is_ours(&json!({"Config": {"Env": ["PATH=/bin", format!("HAMN_DEV_FIXTURE={FIXTURE}")]}})));
        for config in [json!({"Env": ["PATH=/bin"]}), json!({"Env": null}), json!(null)] {
            assert!(!is_ours(&json!({"Config": config})), "{config}");
        }
    }
}
