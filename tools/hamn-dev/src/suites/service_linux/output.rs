//! What a service prints, and clients that do not read.
use super::app::LINE;
use super::home::{Got, Home, Lab, sudo, user};
use super::{Scenario, When, scenario};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::DirBuilderExt;
use std::time::{Duration, Instant};

pub fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("log_limit", When::Shared, log_limit),
        scenario("full_log_stop", When::Shared, full_log_stop),
        scenario("stop_with_unread_client/that_sleeps", When::Shared, |lab| stop_with_unread_client(lab, true)),
        scenario("stop_with_unread_client/that_never_sleeps", When::Shared, |lab| stop_with_unread_client(lab, false)),
    ]
}

const FILE: usize = 10 << 20;

fn number(line: &str) -> usize {
    assert_eq!(line.len(), LINE - 1, "not a whole line: {line:?}");
    line.parse().unwrap_or_else(|_| panic!("not a line of the service: {line:?}"))
}
/// Two files of 10 MiB each at most, with the last lines and all of them in
/// order.
fn log_limit(lab: &Lab) {
    let home = Home::new(lab, "log", "serve 80", true).started();
    let printed = 36 << 20;
    home.get(&format!("/print/{printed}")).start();
    let read = |file: &str| fs::read_to_string(home.folder().join("logs").join(file)).expect("a log");
    let last = printed / LINE;
    home.until("the last line is there", 20, || read("service.log").trim_end().ends_with(&format!("{last:063}")));
    let (previous, now) = (read("service.previous.log"), read("service.log"));
    assert!(previous.len() <= FILE && now.len() <= FILE, "{} and {}", previous.len(), now.len());
    assert!(previous.len() + now.len() >= FILE, "{} and {}", previous.len(), now.len());
    // A file ends at a byte, so the first line can be the rest of one.
    let numbers: Vec<usize> = (previous + &now).lines().skip(1).map(number).collect();
    assert!(numbers.windows(2).all(|pair| pair[1] == pair[0] + 1), "a line is missing");
    assert_eq!(numbers.last(), Some(&last));
    assert_eq!(fs::read_dir(home.folder().join("logs")).unwrap().count(), 2);
}

/// Its output is still read when none of it can be written, also while the
/// service stops: otherwise it would wait in `write` until it is killed.
fn full_log_stop(lab: &Lab) {
    let home = Home::new(lab, "full", "chatty 80", true);
    home.done("apply");
    let logs = home.folder().join("logs");
    if !logs.exists() {
        fs::DirBuilder::new().mode(0o700).create(&logs).unwrap();
    }
    let options = format!("size=256k,mode=700,uid={0},gid={0}", user());
    sudo(&["mount", "-t", "tmpfs", "-o", &options, "hamn-lx", logs.to_str().unwrap()]);
    let home = home.started();
    home.get(&format!("/print/{}", 8 << 20)).start();
    assert_eq!(home.get("/").start(), 1);
    let began = Instant::now();
    home.stopped("after vm stop");
    let container = home.engine.get(&format!("/containers/{}/json", home.container().id)).unwrap();
    assert_eq!(container["State"]["ExitCode"], 0, "after {:?}: {}", began.elapsed(), container["State"]);
    sudo(&["umount", logs.to_str().unwrap()]);
    home.done("start");
    assert_eq!(home.get("/").start(), 2);
}

/// A client that asked for much and takes none of it must not hold up the stop.
fn stop_with_unread_client(lab: &Lab, idle: bool) {
    let home = Home::new(lab, "unread", "serve 80", idle).started();
    let mut client = TcpStream::connect(("127.0.0.1", home.port)).unwrap();
    write!(client, "GET /big/{} HTTP/1.1\r\nHost: web\r\n\r\n", 1 << 30).unwrap();
    home.until("the client is counted", 10, || home.done("status")["openConnections"] == 1);
    // Until every buffer between them is full.
    std::thread::sleep(Duration::from_secs(1));
    let began = Instant::now();
    home.done("stop");
    assert!(began.elapsed().as_secs() < 30, "after {:?}", began.elapsed());
    home.refused("after vm stop");
    home.nothing_is_on("after vm stop");
    // What was on its way, and then the end.
    client.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let mut count = 0;
    let mut buffer = vec![0; 1 << 20];
    let ended = loop {
        match client.read(&mut buffer) {
            Ok(0) => break true,
            Ok(read) => count += read,
            Err(error) => break error.kind() == std::io::ErrorKind::ConnectionReset,
        }
    };
    assert!(ended && count < 1 << 30, "{count} bytes");
    home.done("start");
    assert!(matches!(home.get("/"), Got::Answer(200, _)));
}
