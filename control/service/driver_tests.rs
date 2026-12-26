//! Runs in a fake engine whose service answers with what it is sent.
use super::*;
use crate::service::{
    fake_engine::{App, How, Image, When},
    policy::identity::Object,
    store::{Replacement, Start},
    wake::bench::{Bench, HURRY, client, until},
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The least that a definition can have.
const SHORT: &str = "idleSeconds: 10";

#[tokio::test]
async fn a_connection_wakes() {
    let bench = Bench::new("d-wakes").await;
    let web = bench.add("web", &bench.app, SHORT).await;
    bench.open("web").await;
    assert!(bench.is_asleep("web").await && bench.busy().is_empty());
    let _client = client(web).await.unwrap();
    assert!(bench.container("web").0 && bench.promised("web"));
    let outcome = bench.outcome("web").unwrap();
    assert_eq!((outcome.result.as_str(), outcome.failures), ("ready", 0));
}

#[tokio::test]
async fn unused_goes_to_sleep() {
    let bench = Bench::new("d-sleeps").await;
    let web = bench.add("web", &bench.app, SHORT).await;
    bench.open("web").await;
    drop(client(web).await.unwrap());
    until("asleep", || bench.is_asleep("web")).await;
    assert_eq!((bench.busy(), bench.promised("web")), (Vec::new(), false));
    // The same container again, with what it wrote.
    drop(client(web).await.unwrap());
    assert_eq!(bench.container("web").1.len(), 2);
}

/// Requirements 4.7 and 6.5.
#[tokio::test]
async fn a_look_neither_keeps_it_awake_nor_hides_what_it_did_not_ask() {
    let bench = Bench::new("d-looks").await;
    let web = bench.add("web", &bench.app, SHORT).await;
    bench.open("web").await;
    let context = bench.context("web");
    let look = async || crate::service::view::status(&context, &bench.openers, None).await.unwrap();
    let wake = look().await["wake"].clone();
    assert_eq!((&wake["admitted"], &wake["error"], &wake["lastCheckedMs"]), (&Value::Null, &"notChecked".into(), &Value::Null));
    assert!(wake["reason"].as_str().is_some_and(|why| why.contains("another kernel")), "{wake}");

    let before = clock::wall_ms();
    drop(client(web).await.unwrap());
    let answered = clock::wall_ms();
    until("asleep", async || {
        look().await;
        bench.is_asleep("web").await
    })
    .await;
    // It was measured before the start, whenever the run ended.
    let checked = look().await["wake"]["lastCheckedMs"].as_i64().unwrap();
    assert!((before..=answered).contains(&checked), "{before} {checked} {answered}");
}

/// Requirement 4.3: no byte moves for longer than `idleSeconds`.
#[tokio::test]
async fn a_silent_connection_keeps_it_awake() {
    let bench = Bench::new("d-silent").await;
    let web = bench.add("web", &bench.app, SHORT).await;
    bench.open("web").await;
    let mut client = client(web).await.unwrap();
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert!(bench.container("web").0);
    client.write_all(b"more").await.unwrap();
    let mut answer = [0; 4];
    client.read_exact(&mut answer).await.unwrap();
    assert_eq!((&answer, bench.container("web").1.len()), (b"more", 1));
    drop(client);
    until("asleep", || bench.is_asleep("web")).await;
}

/// Requirement 2.5.
#[tokio::test]
async fn a_wake_goes_on_without_its_client() {
    let bench = Bench::new("d-leaves").await;
    bench.engine.app(App { ready_after: Some(Duration::from_secs(1)), ..App::default() });
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.open("web").await;
    let client = tokio::net::TcpStream::connect(web).await.unwrap();
    until("starting", async || bench.report("web").await.is_some_and(|report| report.state == "starting")).await;
    drop(client);
    until("ready", async || bench.outcome("web").is_some_and(|outcome| outcome.result == "ready")).await;
    assert_eq!((bench.container("web").0, bench.container("web").1.len()), (true, 1));
}

#[tokio::test]
async fn a_hundred_wait_for_one_wake() {
    let bench = Bench::new("d-hundred").await;
    bench.engine.app(App { ready_after: Some(Duration::from_millis(500)), ..App::default() });
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.open("web").await;
    let clients = futures_util::future::join_all((0..100).map(|_| client(web))).await;
    assert_eq!(clients.iter().filter(|client| client.is_ok()).count(), 100);
    assert_eq!(bench.container("web").1.len(), 1);
}

/// `web` connects to `db` in the moment it starts, and `db` sleeps.
async fn web_and_db(label: &str, web_after: u64, db_after: u64) -> Bench {
    let bench = Bench::within(label, HURRY).await;
    let ready = |after| App { ready_after: Some(Duration::from_millis(after)), ..App::default() };
    bench.engine.app(ready(db_after));
    let connects = vec![("db".into(), b"select".to_vec())];
    let web = Image { app: App { connects, ..ready(web_after) }, ..Image::default() };
    let web = bench.engine.image("web", web);
    bench.add("db", &bench.app, "idleSeconds: 60").await;
    bench.add("web", &web, "idleSeconds: 60\nconnects: [db]").await;
    bench
}

#[tokio::test]
async fn target_is_reached_while_starting() {
    let bench = web_and_db("d-target", 0, 300).await;
    bench.start("web").await.unwrap();
    until("the answer of db", async || bench.container("web").1.iter().any(|line| line.starts_with("db said"))).await;
}

/// Requirement 11.2: each one wakes the next. `end` connects to nothing.
#[tokio::test]
async fn a_target_wakes_its_own_target() {
    let bench = Bench::new("d-chain").await;
    let to = |name: &str| Image {
        app: App { connects: vec![(name.into(), b"select".to_vec())], ..App::default() },
        ..Image::default()
    };
    let (web, db) = (bench.engine.image("web", to("db")), bench.engine.image("db", to("end")));
    bench.add("end", &bench.app, "idleSeconds: 60").await;
    bench.add("db", &db, "idleSeconds: 60\nconnects: [end]").await;
    let web = bench.add("web", &web, "idleSeconds: 60\nconnects: [db]").await;
    for name in ["end", "db", "web"] {
        bench.open(name).await;
    }
    assert!(bench.busy().is_empty());
    let _client = client(web).await.unwrap();
    for (name, said) in [("web", "db said"), ("db", "end said")] {
        until(said, async || bench.container(name).1.iter().any(|line| line.starts_with(said))).await;
    }
    assert!(["end", "db", "web"].iter().all(|name| bench.container(name).0));
}

/// The wait for db is longer than what is left of the deadline of web.
#[tokio::test]
async fn target_wait_stops_the_deadline() {
    let bench = web_and_db("d-deadline", 2800, 1600).await;
    bench.start("web").await.unwrap();
}

#[tokio::test]
async fn end_before_started_is_an_end() {
    let bench = Bench::new("d-ends").await;
    bench.engine.app(App { exits_after: Some((Duration::ZERO, 3)), ready_after: None, ..App::default() });
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    let failure = bench.start("web").await.err().unwrap();
    assert_eq!(failure.code, "operationFailed");
    assert_eq!(failure.details.unwrap()["exitCode"], 3);
    assert_eq!((bench.busy(), bench.promised("web")), (Vec::new(), false));
}

#[tokio::test]
async fn helper_end_turns_off() {
    for (label, hangs) in [("d-helper", false), ("d-helper-hang", true)] {
        let (bench, web) = Bench::on(label).await;
        let _client = client(web).await.unwrap();
        if hangs {
            let made = bench.store.service("web").unwrap().holdings().unwrap().unwrap().containers;
            bench.engine.fail(&format!("POST /containers/{}/stop", made["7"].id), 1, When::Before, How::Hold);
        }
        let helper = bench.store.service("web").unwrap().names().name(&Object::InnerHelper);
        bench.docker("web").await.remove(&helper).await.unwrap();
        until("off", || bench.is_asleep("web")).await;
        assert_eq!((bench.busy(), bench.promised("web")), (Vec::new(), false));
        assert_eq!(bench.outcome("web").unwrap().reason.as_deref(), Some("guest"));
    }
}

#[tokio::test]
async fn hanging_stop_ends() {
    for (label, lines) in [("d-hangs", "idleSeconds: 60"), ("d-hangs-0", "")] {
        let bench = Bench::new(label).await;
        let web = bench.add("web", &bench.app, lines).await;
        bench.start("web").await.unwrap();
        let _client = client(web).await.unwrap();
        let made = bench.store.service("web").unwrap().holdings().unwrap().unwrap().containers;
        let stop = format!("POST /containers/{}/stop", made["7"].id);
        bench.engine.fail(&stop, 1, When::Before, How::Hold);
        bench.stop("web").await.unwrap();
        assert_eq!((bench.busy(), bench.promised("web")), (Vec::new(), false), "{lines}");
    }
}

/// Row 17-14.
#[tokio::test]
async fn never_sleeps() {
    let bench = Bench::new("d-never").await;
    let web = bench.add("web", &bench.app, "").await;
    bench.open("web").await;
    until("on without a connection", async || bench.outcome("web").is_some_and(|last| last.result == "ready")).await;
    assert_eq!(bench.container("web").1.len(), 1);
    // It is stopped from outside.
    let made = bench.store.service("web").unwrap().holdings().unwrap().unwrap().containers;
    bench.docker("web").await.stop(&made["7"].id, Duration::ZERO).await.unwrap();
    until("on again", async || bench.container("web").1.len() == 2 && bench.container("web").0).await;
    drop(client(web).await.unwrap());
    bench.stop("web").await.unwrap();
    assert!(bench.busy().is_empty());
}

/// How often a service that never sleeps and always ends is started in 4 s.
async fn starts(label: &str, token: Option<&str>) -> usize {
    let bench = Bench::new(label).await;
    bench.engine.app(App { exits_after: Some((Duration::ZERO, 1)), ready_after: None, ..App::default() });
    bench.add("web", &bench.app, "").await;
    if let Some(token) = token {
        let start = Start { schema_version: 1, token: token.into(), opens: false };
        bench.store.service("web").unwrap().write(Record::Start, &start).unwrap();
    }
    bench.open("web").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    bench.container("web").1.len()
}

/// A token means one start without the back-off, not one at every run.
#[tokio::test]
async fn left_token() {
    let (without, with) = tokio::join!(starts("d-none", None), starts("d-left", Some("dead")));
    assert!(without > 0 && with <= without + 1, "{without} starts, and {with} with a token that was left");
}

#[tokio::test]
async fn backoff_is_reset() {
    let bench = Bench::new("d-reset").await;
    bench.engine.app(App { exits_after: Some((Duration::ZERO, 1)), ready_after: None, ..App::default() });
    let web = bench.add("web", &bench.app, SHORT).await;
    bench.open("web").await;
    for failures in 1..=2 {
        until("another failure", async || {
            let _ = client(web).await;
            bench.outcome("web").is_some_and(|outcome| outcome.failures >= failures)
        })
        .await;
    }
    bench.engine.app(App::default());
    // By vm start, although the last failure was just now.
    bench.start("web").await.unwrap();
    until("asleep", || bench.is_asleep("web")).await;
    assert_eq!(bench.outcome("web").unwrap().failures, 0);
}

#[tokio::test]
async fn status_while_starting() {
    let bench = Bench::new("d-status").await;
    bench.engine.app(App { ready_after: Some(Duration::from_secs(1)), ..App::default() });
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.open("web").await;
    let version = bench.store.service("web").unwrap().version().unwrap();
    let waiting = tokio::spawn(client(web));
    until("starting, with its connections", async || {
        let report = bench.report("web").await.unwrap();
        report.state == "starting" && report.counts.is_some() && report.version == version
    })
    .await;
    assert!(bench.report("web").await.unwrap().ready_since_ms.is_none());
    let _client = waiting.await.unwrap().unwrap();
    let report = bench.report("web").await.unwrap();
    assert_eq!((report.state.as_str(), report.counts.unwrap().open), ("running", 1));
    assert!(report.ready_since_ms.is_some());
}

#[tokio::test]
async fn engine_goes_and_returns() {
    let (bench, web) = Bench::on("d-engine").await;
    let _client = client(web).await.unwrap();
    bench.engine.off(true);
    tokio::time::sleep(Duration::from_millis(500)).await;
    bench.engine.on();
    until("an answer", async || client(web).await.is_ok()).await;
    assert_eq!(bench.container("web").1.len(), 2);
}

/// Row 17-17, in real time, since the machine reads the clocks of the computer:
/// longer than the longest pause between two attempts.
#[tokio::test]
async fn engine_off_long() {
    let bench = Bench::new("d-off").await;
    let web = bench.add("web", &bench.app, "").await;
    bench.start("web").await.unwrap();
    bench.engine.off(true);
    tokio::time::sleep(Duration::from_secs(65)).await;
    assert!(bench.report("web").await.is_some(), "its address is closed");
    assert_eq!(bench.container("web"), (false, vec![bench.container("web").1[0].clone()]));
    bench.engine.on();
    // By itself, after that pause and an attempt.
    let again = async {
        while !(bench.container("web").0 && bench.report("web").await.is_some_and(|report| report.state == "running")) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(80), again).await.expect("on again");
    client(web).await.unwrap();
    assert_eq!(bench.container("web").1.len(), 2);
}

/// The engine answers a run again that has given up on it, and another run is on
/// meanwhile.
#[tokio::test]
async fn a_run_that_ended_unconfirmed_does_not_touch_the_next() {
    let (bench, web) = Bench::on("d-unconfirmed").await;
    // The question of the stop, and that of the forced one.
    for nth in 1..=2 {
        bench.engine.fail("GET /containers/json", nth, When::Before, How::Hold);
    }
    bench.stop("web").await.unwrap();
    bench.start("web").await.unwrap();
    let mut client = client(web).await.unwrap();
    bench.engine.release();
    let read = tokio::time::timeout(Duration::from_secs(3), tokio::io::AsyncReadExt::read_u8(&mut client)).await;
    assert!(read.is_err(), "nobody asked the second run to stop: {read:?}");
    assert!(bench.container("web").0 && bench.promised("web"));
}

/// Requirement 13.21: the engine can carry out a start long after the run that
/// asked for it was told to end.
#[tokio::test]
async fn a_start_that_comes_late_is_stopped_too() {
    let bench = Bench::new("d-late").await;
    let _web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let id = bench.store.service("web").unwrap().holdings().unwrap().unwrap().containers["7"].id.clone();
    let start = format!("POST /containers/{id}/start");
    bench.engine.fail(&start, 1, When::Before, How::Slow(Duration::from_secs(4)));
    let stop = async {
        until("the start", async || bench.engine.requests().iter().any(|one| one.starts_with(&start))).await;
        bench.stop("web").await.unwrap();
        assert!(!bench.container("web").0 && !bench.promised("web"));
    };
    assert!(tokio::join!(bench.start("web"), stop).0.is_err());
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (runs, starts) = bench.container("web");
    assert!(!runs, "it runs after the stop: {starts:?}");
}

/// The engine keeps the attachment of a container that it did not start.
#[tokio::test]
async fn the_output_of_a_start_that_failed_is_not_written_by_the_next() {
    let bench = Bench::new("d-twice").await;
    bench.engine.app(App { prints: b"hello\n".to_vec(), ..App::default() });
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let service = bench.store.service("web").unwrap();
    let id = service.holdings().unwrap().unwrap().containers["7"].id.clone();
    bench.engine.fail(&format!("POST /containers/{id}/start"), 1, When::Before, How::Status(500, "no"));
    assert!(bench.start("web").await.is_err());
    // This one is given up while it waits for the engine.
    bench.engine.fail(&format!("POST /containers/{id}/start"), 1, When::Before, How::Hold);
    let stop = async {
        let asked = |one: &String| one.starts_with(&format!("POST /containers/{id}/start"));
        until("the second start", async || bench.engine.requests().iter().filter(|one| asked(one)).count() == 2).await;
        bench.stop("web").await.unwrap();
    };
    assert!(tokio::join!(bench.start("web"), stop).0.is_err());
    bench.start("web").await.unwrap();
    drop(client(web).await.unwrap());
    bench.stop("web").await.unwrap();
    let (lines, _) = output::tail(&service.dir().join("logs"), 50, &[]).unwrap();
    assert_eq!(lines, ["hello"]);
}

/// `web` with the secret `hunter2`, while a wake waits for the output of the
/// container, which has the environment already. The ID of the container and that
/// client.
async fn attaching(bench: &Bench, web: std::net::SocketAddr) -> (String, tokio::task::JoinHandle<bool>) {
    let service = bench.store.service("web").unwrap();
    let text = service.config().unwrap().unwrap().replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]");
    service.set_config(&text.replace("  rootDisk", "  secrets: {KEY: hunter2}\n  rootDisk")).unwrap();
    let container = service.holdings().unwrap().unwrap().containers["7"].id.clone();
    let attach = format!("POST /containers/{container}/attach");
    bench.engine.fail(&attach, 1, When::Before, How::Slow(Duration::from_millis(500)));
    bench.open("web").await;
    let waiting = tokio::spawn(async move { client(web).await.is_ok() });
    until("it is attached to", async || bench.engine.requests().iter().any(|one| one.starts_with(&attach))).await;
    (container, waiting)
}

/// Requirement 12.13, also when somebody has removed config.yaml by then.
#[tokio::test]
async fn the_log_hides_the_secrets_of_the_version_that_runs() {
    let bench = Bench::new("d-gone").await;
    bench.engine.app(App { prints: b"key hunter2\n".to_vec(), ..App::default() });
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let (_, waiting) = attaching(&bench, web).await;
    let folder = bench.store.service("web").unwrap().dir();
    std::fs::remove_file(folder.join("config.yaml")).unwrap();
    assert!(waiting.await.unwrap());
    let lines = || output::tail(&folder.join("logs"), 50, &[]).unwrap().0;
    until("its line", async || !lines().is_empty()).await;
    assert_eq!(lines(), ["key [redacted]"]);
}

/// A new version can print what the one before has left in the data volume, and
/// after its answer nothing names the old value any more.
#[tokio::test]
async fn the_log_hides_the_secrets_of_the_version_before_too() {
    let bench = Bench::new("d-before").await;
    bench.engine.app(App { prints: b"was hunter1, is hunter2\n".to_vec(), ..App::default() });
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let service = bench.store.service("web").unwrap();
    let previous_config = service.config().unwrap().unwrap().replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]");
    let previous_config = previous_config.replace("  rootDisk", "  secrets: {KEY: hunter1}\n  rootDisk");
    let left = Replacement { schema_version: 1, previous_config, was_stopped: false };
    service.write(Record::Replacement, &left).unwrap();
    let (_, waiting) = attaching(&bench, web).await;
    assert!(waiting.await.unwrap());
    let lines = || output::tail(&service.dir().join("logs"), 50, &[]).unwrap().0;
    until("its line", async || !lines().is_empty()).await;
    assert_eq!(lines(), ["was [redacted], is [redacted]"]);
}

/// The same for what the engine says, and one that cannot be read.
#[tokio::test]
async fn the_outcome_hides_the_secrets_of_the_version_that_ran() {
    let bench = Bench::new("d-outcome").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let (container, waiting) = attaching(&bench, web).await;
    let start = format!("POST /containers/{container}/start");
    bench.engine.fail(&start, 1, When::Before, How::Status(500, "no such program: hunter2"));
    std::fs::write(bench.store.service("web").unwrap().dir().join("config.yaml"), "damaged").unwrap();
    assert!(!waiting.await.unwrap());
    let message = bench.outcome("web").unwrap().message.unwrap();
    assert!(message.contains("no such program: [redacted]"), "{message}");
}

/// A `vm apply --start` was killed, and its version answers later, while the
/// note of that cannot be written.
#[tokio::test]
async fn a_version_that_answers_is_the_one_to_go_back_to_without_the_note() {
    let bench = Bench::new("d-note").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let service = bench.store.service("web").unwrap();
    let previous_config = service.config().unwrap().unwrap().replace("idleSeconds: 60", "idleSeconds: 61");
    let left = Replacement { schema_version: 1, previous_config, was_stopped: false };
    service.write(Record::Replacement, &left).unwrap();
    // Nothing can take the place of a folder that is not empty.
    std::fs::create_dir_all(service.dir().join("service-answered.json/x")).unwrap();
    bench.open("web").await;
    drop(client(web).await.unwrap());
    assert!(service.unsettled().unwrap().is_none());
}

#[tokio::test]
async fn a_time_of_the_last_failure_that_no_clock_has_ends_nothing() {
    let bench = Bench::new("d-time").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let last = Outcome { schema_version: 1, failures: 1, last_failure_ms: Some(i64::MIN), ..Outcome::default() };
    bench.store.service("web").unwrap().write(Record::Outcome, &last).unwrap();
    bench.open("web").await;
    client(web).await.unwrap();
}

/// As when no descriptor is left: one waits for as long as the run lasts, and
/// every accept fails.
#[cfg(unix)]
#[tokio::test]
async fn a_connection_that_cannot_be_accepted_does_not_keep_a_stop_waiting() {
    use std::os::fd::{AsRawFd, FromRawFd};
    let bench = Bench::new("d-accept").await;
    let address = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let listen = crate::service::policy::Listen { ipv6: false, port: address.port() };
    let mut listener = Listener::bind(Some(listen), mpsc::channel(1).1).unwrap();
    // Its descriptor becomes that of a pipe at its end.
    let is_listener = |fd: &libc::c_int| {
        // SAFETY: borrowed for one question, which a number that is no socket fails.
        let socket = std::mem::ManuallyDrop::new(unsafe { std::net::TcpListener::from_raw_fd(*fd) });
        socket.local_addr().is_ok_and(|there| there == address)
    };
    let fd = (3..4096).find(is_listener).expect("the listener");
    let (end, _) = std::io::pipe().unwrap();
    // SAFETY: two open descriptors, and the listener keeps the number.
    assert_eq!(unsafe { libc::dup2(end.as_raw_fd(), fd) }, fd);
    bench.engine.off(true);
    let (status, stop) = (watch::channel(Status::default()).0, CancellationToken::new());
    let ended = run(bench.context("web"), &mut listener, &LIMITS, &status, &stop);
    let stops = async {
        until("a failure", async || bench.outcome("web").is_some_and(|last| last.result == "failed")).await;
        stop.cancel();
    };
    let both = async { tokio::join!(ended, stops).0 };
    assert_eq!(tokio::time::timeout(Duration::from_secs(10), both).await.expect("in time"), End::Stopped);
}
