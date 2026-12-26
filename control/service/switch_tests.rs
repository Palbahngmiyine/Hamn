use super::*;
use crate::service::{
    fake_engine::{App, How, Image, When},
    policy::identity::Home,
    store::{Store, TestHome},
    wake::bench::{Bench, HURRY, client, until},
};
use serde_json::{Value, json};
use std::sync::Arc;

fn seconds(count: u64) -> App {
    App { ready_after: Some(Duration::from_secs(count)), ..App::default() }
}

#[tokio::test]
async fn looks_again_under_the_lock() {
    let bench = Bench::new("s-again").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let service = bench.store.service("web").unwrap();
    let held = bench.store.try_lock(LockName::Lifecycle("web".into())).unwrap().unwrap();
    let change = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        service.set_config(&Bench::config(&bench.app, web, 7, "idleSeconds: 61")).unwrap();
        drop(held);
    };
    let (started, ()) = tokio::join!(bench.start("web"), change);
    assert!(started.unwrap().launched);
    assert_eq!(bench.report("web").await.unwrap().version, service.version().unwrap());
    // The same version runs: nothing to do.
    assert!(!bench.start("web").await.unwrap().launched);
    assert_eq!(bench.container("web").1.len(), 1);
}

/// A short secret can be a part of a name or a state, on which a script goes.
#[test]
fn a_result_hides_a_secret_in_what_is_told_in_words_only() {
    let secrets = [b"run".to_vec()];
    let answer = json!({
        "name": "run", "state": "running", "version": "run", "error": "run", "reason": "run", "warnings": ["it run"],
        "lastResult": {"message": "run it", "reason": "running"}, "wake": {"reason": "no run here"},
        "details": {"output": ["run"], "stage": "run"},
    });
    let hidden = json!({
        "name": "run", "state": "running", "version": "run", "error": "run", "reason": "run", "warnings": ["it [redacted]"],
        "lastResult": {"message": "[redacted] it", "reason": "running"}, "wake": {"reason": "no [redacted] here"},
        "details": {"output": ["[redacted]"], "stage": "run"},
    });
    assert_eq!(cleaned(Ok(answer.clone()), &secrets).unwrap(), hidden);
    let failure = Failure { details: Some(answer), ..Failure::new("conflict", "a run") };
    let told = cleaned(Err(failure), &secrets).unwrap_err();
    assert_eq!((told.code.as_str(), told.message.as_str(), told.details), ("conflict", "a [redacted]", Some(hidden)));
}

/// A start that looks again for its opener goes through its targets again.
#[test]
fn what_the_first_round_did_for_the_targets_stays_told() {
    let row = |name: &str, result: &'static str| (name.to_owned(), result, None);
    let first = || vec![row("db", "ready"), row("cache", "registered"), row("mail", "failed")];
    let now = vec![row("db", "unchanged"), row("cache", "failed"), row("mail", "ready"), row("log", "unchanged")];
    let expected = [row("db", "ready"), row("cache", "failed"), row("mail", "ready"), row("log", "unchanged")];
    assert_eq!(with_earlier(first(), now), expected);
    // It was cancelled before it came to the others.
    assert_eq!(with_earlier(first(), vec![row("db", "unchanged")]), first());
    assert_eq!(with_earlier(Vec::new(), first()), first());
}

/// The codes and texts of `operation_finish` in host/core/operation.c.
#[test]
fn an_operation_that_ended_has_its_exit_code() {
    let home = TestHome::new("s-end");
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    let end = |result: Result<()>| {
        note(service, "vm stop", "waiting").unwrap();
        assert!(service.operation().end.is_none(), "it runs");
        ended(service, &result);
        let operation = service.operation();
        let end = operation.end.unwrap();
        (operation.status, end.exit_code, end.error)
    };
    let failed = |code: &str| Err(Failure::new(code, "why"));
    let told = |status: &str, code, error: &str| (status.to_owned(), code, error.to_owned());
    assert_eq!(end(Ok(())), told("completed", 0, ""));
    assert_eq!(end(failed("cancelled")), told("cancelled", 130, "why"));
    assert_eq!(end(failed("outcomeUnknown")), told("outcomeUnknown", 1, "why"));
    assert_eq!(end(failed("operationFailed")), told("failed", 1, "why"));
}

#[tokio::test]
async fn stop_wins() {
    let bench = Bench::new("s-stop").await;
    bench.engine.app(seconds(1));
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let stop = async {
        bench.begins("web").await;
        bench.stop("web").await
    };
    let (started, stopped) = tokio::join!(bench.start("web"), stop);
    stopped.unwrap();
    assert!(started.is_err());
    assert!(client(web).await.is_err() && bench.report("web").await.is_none());
    assert_eq!((bench.busy(), bench.promised("web")), (Vec::new(), false));
    let operation = bench.store.service("web").unwrap().operation();
    let told = (operation.operation.as_str(), operation.phase.as_str(), operation.status.as_str());
    assert_eq!(told, ("vm stop", "stopped", "completed"));
}

/// Row 17-30: the process of the service was killed. Its container still runs,
/// `service-clean` holds the lock and stops it, and a `vm start` comes.
#[tokio::test]
async fn waits_for_the_cleaning() {
    let bench = Bench::new("s-cleaning").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let context = bench.context("web");
    let id = context.service().holdings().unwrap().unwrap().containers["7"].id.clone();
    bench.docker("web").await.start(&id).await.unwrap();
    let ends = format!("POST /containers/{id}/stop");
    bench.engine.fail(&ends, 1, When::Before, How::Hold);
    let cleaning = async {
        let _lifecycle = bench.store.try_lock(LockName::Lifecycle("web".into())).unwrap().unwrap();
        wake::clean(&context, GRACE, Duration::from_secs(15), Probes::Remove).await
    };
    let start = async {
        until("the container is being stopped", async || {
            bench.engine.requests().iter().any(|request| request.starts_with(&ends))
        })
        .await;
        let mut start = std::pin::pin!(bench.start("web"));
        assert!(tokio::time::timeout(Duration::from_secs(1), &mut start).await.is_err(), "it did not wait");
        assert_eq!(bench.container("web").1.len(), 1, "started while it is cleaned");
        bench.engine.release();
        start.await
    };
    let (cleaned, started) = tokio::join!(cleaning, start);
    cleaned.unwrap();
    assert!(started.unwrap().launched);
    client(web).await.unwrap();
    assert_eq!(bench.container("web").1.len(), 2);
}

#[tokio::test]
async fn older_start_closes_nothing() {
    let bench = Bench::new("s-older").await;
    bench.engine.app(seconds(1));
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let cancel = CancellationToken::new();
    let newer = async {
        bench.begins("web").await;
        // The run of the first has the lock, for which the second waits.
        let cancelled = async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel.cancel();
        };
        tokio::join!(bench.start("web"), cancelled).0
    };
    let (older, newer) = tokio::join!(bench.start_until("web", &cancel), newer);
    assert_eq!(older.err().unwrap().code, "cancelled");
    newer.unwrap();
    client(web).await.unwrap();

    // The first is ready, but has not seen it yet when the second finds the
    // service running and the first is cancelled.
    let (context, opener) = (bench.context("web"), bench.openers.instead.clone().unwrap());
    let service = context.service();
    service.write(Record::Start, &Start { schema_version: 1, token: "first".into(), opens: false }).unwrap();
    assert!(!bench.start("web").await.unwrap().launched);
    release(&context, &opener, &service.spec().unwrap().unwrap(), "first", false).await.unwrap();
    client(web).await.unwrap();
}

/// The later one writes its record, ends the run of the first, which leaves no
/// result, and begins its own. `vm stop` ends that run too and takes the record
/// away.
#[tokio::test]
async fn a_start_follows_a_later_one_and_not_a_stop() {
    let bench = Bench::new("s-later").await;
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.open("web").await;
    let (context, opener) = (bench.context("web"), bench.openers.instead.clone().unwrap());
    let service = context.service();
    let spec = service.spec().unwrap().unwrap();
    let start = |token: &str| Start { schema_version: 1, token: token.into(), opens: false };
    let outcome = |token: &str, result: &str| {
        let outcome = Outcome { schema_version: 1, token: Some(token.into()), result: result.into(), ..Outcome::default() };
        service.write(Record::Outcome, &outcome).unwrap()
    };
    let cancel = CancellationToken::new();
    let answer = || answered(service, &opener, &spec, ("first", LastStop::of(service)), 0, &cancel);

    service.write(Record::Start, &start("later")).unwrap();
    let ready = async {
        tokio::time::sleep(Duration::from_millis(300)).await;
        outcome("later", "ready");
    };
    let (followed, ()) = tokio::join!(answer(), ready);
    assert_eq!(followed.unwrap().token.as_deref(), Some("later"));

    service.remove(Record::Start).unwrap();
    outcome("before", "ready");
    assert_eq!(answer().await.err().unwrap().code, "stopped");
}

/// Another start has opened the address and waits for its answer: it follows
/// this one, and leaves the address to it.
#[tokio::test]
async fn the_last_of_two_starts_that_fail_closes_the_address() {
    let bench = Bench::within("s-two", HURRY).await;
    bench.engine.app(App { ready_after: None, ..App::default() });
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    let service = bench.store.service("web").unwrap();
    for (result, stays) in [("failed", false), ("ready", true)] {
        bench.open("web").await;
        let start = br#"{"schemaVersion":1,"token":"first","opens":true}"#;
        crate::private_files::replace(&service.dir().join("service-start.json"), start).unwrap();
        let outcome = Outcome { token: Some("first".into()), result: result.into(), ..Outcome::default() };
        service.write(Record::Outcome, &outcome).unwrap();
        assert!(bench.start("web").await.is_err());
        assert_eq!(bench.report("web").await.is_some(), stays, "the first is {result}");
    }
}

#[tokio::test]
async fn a_start_that_fails_closes_what_it_opened() {
    let bench = Bench::within("s-fails", HURRY).await;
    bench.engine.app(App { ready_after: None, ..App::default() });
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let failure = bench.start("web").await.err().unwrap();
    assert_eq!((failure.code.as_str(), &failure.details.unwrap()["waitedForPort"]), ("operationFailed", &json!(80)));
    assert!(client(web).await.is_err() && bench.report("web").await.is_none());
    // One that was open before stays.
    bench.open("web").await;
    bench.start("web").await.err().unwrap();
    assert!(bench.report("web").await.is_some());
}

/// An engine that is slow, or loads the helper: longer than a run that is over
/// is waited for.
#[tokio::test]
async fn a_run_that_prepares_is_no_run_that_ended() {
    let bench = Bench::new("s-prepares").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.engine.fail("GET /info", 1, When::Before, How::Hold);
    let release = async {
        tokio::time::sleep(Duration::from_millis(7500)).await;
        bench.engine.release();
    };
    let (started, ()) = tokio::join!(bench.start("web"), release);
    assert!(started.unwrap().launched);
    client(web).await.unwrap();
    bench.stop("web").await.unwrap();

    // Its run has the lock, and is ended for a start that is cancelled.
    bench.engine.fail("GET /info", 1, When::Before, How::Hold);
    let cancel = CancellationToken::new();
    let cancelled = async {
        until("starting", async || bench.report("web").await.is_some_and(|report| report.state == "starting")).await;
        cancel.cancel();
        Instant::now()
    };
    let (started, since) = tokio::join!(bench.start_until("web", &cancel), cancelled);
    assert_eq!(started.err().unwrap().code, "cancelled");
    assert!(since.elapsed() < Duration::from_secs(10));
    assert!(bench.report("web").await.is_none() && bench.busy().is_empty());

    bench.engine.fail("GET /info", 1, When::Before, How::Hold);
    let stopped = async {
        until("starting", async || bench.report("web").await.is_some_and(|report| report.state == "starting")).await;
        bench.stop("web").await
    };
    let (started, stopped) = tokio::join!(bench.start("web"), stopped);
    stopped.unwrap();
    assert_eq!(started.err().unwrap().code, "stopped");
    assert!(bench.report("web").await.is_none() && bench.busy().is_empty());
}

/// `vm stop` closes the address first and takes the record of the start away
/// last, after the run has ended.
#[tokio::test]
async fn an_address_that_a_stop_closes_is_not_lost() {
    let home = TestHome::new("s-lost");
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    let spec = service.spec().unwrap().unwrap();
    service.write(Record::Start, &Start { schema_version: 1, token: "own".into(), opens: false }).unwrap();
    // In the open list, and the process that holds the address does not run.
    let opener = Opener::Resident(crate::service::resident::Client::new(home.store.clone()));
    let open = |open: &mut std::collections::BTreeMap<_, _>| { open.insert("web".into(), Default::default()); };
    crate::service::resident::change_list(&home.store, open).await.unwrap();
    let cancel = CancellationToken::new();
    let failure = async |last_stop| answered(service, &opener, &spec, ("own", last_stop), 0, &cancel).await.err().unwrap();
    let code = async |last_stop| failure(last_stop).await.code;
    let before = LastStop::of(service);
    note(service, "vm start", "launched").unwrap();
    assert_eq!(code(before).await, "operationFailed");
    note(service, "vm stop", "stopping").unwrap();
    assert_eq!(code(before).await, "stopped");
    // The start that began meanwhile has written its own name since.
    let under_way = LastStop::of(service);
    note(service, "vm start", "launched").unwrap();
    assert_eq!(code(before).await, "stopped");
    // It goes on, or it was killed: nobody can tell, so both reasons are named.
    let message = failure(under_way).await.message;
    assert!(message.contains("was lost while it started") && message.contains("an earlier vm stop"), "{message}");
    // The next one finds a stop that is over.
    assert_eq!(code(LastStop::of(service)).await, "operationFailed");
}

/// Whatever cannot be read, the address is closed and the run ends its
/// container. Without the record of the engine nothing confirms it.
#[tokio::test]
async fn damaged_records() {
    for (label, file, is_confirmed) in [
        ("s-config", "config.yaml", true),
        ("s-record", "service-replacement.json", true),
        ("s-engine", "service-engine.json", false),
    ] {
        let (bench, web) = Bench::on(label).await;
        let service = bench.store.service("web").unwrap();
        std::fs::write(service.dir().join(file), "{").unwrap();
        let stopped = bench.stop("web").await;
        let code = stopped.err().map(|failure| failure.code);
        assert_eq!(code.as_deref(), if is_confirmed { None } else { Some("recordInvalid") }, "{file}");
        assert!(client(web).await.is_err(), "{file}");
        assert!(bench.busy().is_empty(), "{file}");
    }
}

#[tokio::test]
async fn other_home() {
    let (bench, web) = Bench::on("s-home").await;
    let home = Home::new("1000", bench.store.root.as_os_str().as_encoded_bytes(), Some("another"));
    let store = Arc::new(Store { root: bench.store.root.clone(), home, system: bench.store.system });
    let context = Context { store: store.clone(), ..bench.context("web") };
    let failure = end(&context, &bench.openers, &CancellationToken::new()).await.err().unwrap();
    for hash in [store.home.to_string(), bench.store.home.to_string()] {
        assert!(failure.message.contains(&hash), "{}", failure.message);
    }
    assert!(client(web).await.is_err());
}

#[tokio::test]
async fn too_much_memory() {
    let bench = Bench::new("s-memory").await;
    bench.add("db", &bench.app, "idleSeconds: 60").await;
    bench.add("web", &bench.app, "idleSeconds: 60\nconnects: [db]").await;
    let both = |started: &Started| started.warnings.iter().any(|warning| warning.contains("256 MiB"));
    bench.engine.info("MemTotal", (200_u64 << 20).into());
    let started = bench.start("web").await.unwrap();
    assert!(both(&started), "{:?}", started.warnings);
    assert_eq!(started.targets, [("db".to_owned(), "registered", None)]);
    assert!(bench.is_asleep("db").await);
    bench.stop("web").await.unwrap();
    bench.engine.info("MemTotal", (256_u64 << 20).into());
    let started = bench.start("web").await.unwrap();
    assert!(!both(&started), "{:?}", started.warnings);
    assert_eq!(started.targets, [("db".to_owned(), "unchanged", None)]);
}

/// `web` connects to `db`, which never sleeps and whose program does `app`.
async fn web_beside_db(label: &str, app: App) -> Bench {
    let bench = Bench::within(label, HURRY).await;
    let db = bench.engine.image("db", Image { app, ..Image::default() });
    bench.add("db", &db, "").await;
    bench.add("web", &bench.app, "idleSeconds: 60\nconnects: [db]").await;
    bench
}
/// Name, result and the beginning of the message.
fn told<'a>(targets: &'a [(String, &'static str, Option<String>)]) -> Vec<(&'a str, &'static str, &'a str)> {
    let begin = |message: &'a Option<String>| message.as_deref().map_or("", |text| text.split(':').next().unwrap());
    targets.iter().map(|(name, result, message)| (name.as_str(), *result, begin(message))).collect()
}

#[tokio::test]
async fn a_target_that_never_sleeps_answers_before_the_service_starts() {
    let bench = web_beside_db("s-target", App { ready_after: Some(Duration::from_secs(1)), ..App::default() }).await;
    let started = bench.start("web").await.unwrap();
    assert_eq!(told(&started.targets), [("db", "ready", "")]);
    let db = bench.store.service("db").unwrap();
    let (operation, outcome) = (db.operation(), bench.outcome("db").unwrap());
    assert_eq!((operation.operation.as_str(), operation.status.as_str()), ("vm start", "completed"));
    assert_eq!(db.read::<Start>(Record::Start).unwrap(), None);
    assert!(outcome.time_ms <= bench.outcome("web").unwrap().time_ms);
    bench.stop("web").await.unwrap();
    assert_eq!(told(&bench.start("web").await.unwrap().targets), [("db", "unchanged", "")]);
}

/// It keeps its address and is tried again, and the service starts all the same.
#[tokio::test]
async fn a_target_that_does_not_answer_is_told_and_stays_open() {
    let bench = web_beside_db("s-target-no", App { ready_after: None, ..App::default() }).await;
    let started = bench.start("web").await.unwrap();
    assert_eq!(told(&started.targets), [("db", "failed", "service db did not answer")]);
    assert!(started.launched && bench.report("db").await.is_some());

    let bench = web_beside_db("s-target-full", App::default()).await;
    bench.engine.info("MemTotal", (100_u64 << 20).into());
    let (context, cancel) = (bench.context("web"), CancellationToken::new());
    let settings = crate::service::admission::recorded(context.service()).unwrap();
    let opener = who_opens(&context, &bench.openers).await.unwrap();
    let (targets, untold) = open_targets(&context, &bench.openers, &opener, &settings, &cancel).await;
    assert!(untold.is_none());
    assert_eq!(told(&targets), [("db", "refused", "service db did not answer")]);
    assert!(bench.report("db").await.is_some());
}

/// As on macOS, where every start removes the last result.
#[tokio::test]
async fn a_target_that_is_opened_to_sleep_has_no_earlier_failures() {
    let bench = Bench::new("s-history").await;
    let db = bench.add("db", &bench.app, "idleSeconds: 60").await;
    bench.add("web", &bench.app, "idleSeconds: 60\nconnects: [db]").await;
    let now = super::super::clock::wall_ms();
    let failed = Outcome { result: "failed".into(), failures: 6, last_failure_ms: Some(now), time_ms: now, ..Outcome::default() };
    bench.store.service("db").unwrap().write(Record::Outcome, &failed).unwrap();
    assert_eq!(told(&bench.start("web").await.unwrap().targets), [("db", "registered", "")]);
    client(db).await.unwrap();
}

#[tokio::test]
async fn a_cancel_while_a_target_starts_is_the_end() {
    let bench = web_beside_db("s-target-end", App { ready_after: None, ..App::default() }).await;
    let cancel = CancellationToken::new();
    let cancelled = async {
        bench.begins("db").await;
        cancel.cancel();
    };
    let failure = tokio::join!(bench.start_until("web", &cancel), cancelled).0.err().unwrap();
    assert_eq!(failure.code, "cancelled");
    assert!(bench.report("web").await.is_none() && bench.container("web").1.is_empty());
    assert!(bench.report("db").await.is_some());
}

/// Services whose units a fake of systemd has.
#[cfg(unix)]
mod of_systemd {
    use super::*;
    use crate::service::{
        address::{Door, answers},
        admission, driver,
        mesh::Mesh,
        resident::{Client, Host, change_list},
        store::Kind,
        systemd::tests::Fake,
    };

    async fn open(label: &str) -> (Fake, Context, Openers) {
        let fake = Fake::new(label, TestHome::CONFIG);
        fake.open().await.unwrap();
        fake.web().update_holdings(|holdings| holdings.opener = Some(Kind::Systemd)).unwrap();
        fake.done();
        let store = fake.home.store.clone();
        let mesh = Mesh::Sockets(store.clone());
        let context = Context { store, engines: Default::default(), mesh, name: "web".into(), making: Default::default() };
        let openers = Openers { instead: Some(Opener::Systemd(fake.manager.clone())) };
        (fake, context, openers)
    }
    async fn start(context: &Context, openers: &Openers) -> Result<Started> {
        let settings = admission::recorded(context.service()).unwrap();
        bring_up(context, openers, Purpose::Start, &settings, &CancellationToken::new()).await
    }
    fn restarts(fake: &Fake) -> usize {
        fake.done().iter().filter(|call| call.starts_with("restart")).count()
    }

    /// Row 17-29: a computer that has a user manager since, or whose manager did
    /// not answer before.
    #[tokio::test]
    async fn opener_changes() {
        for (label, listens) in [("s-changes", true), ("s-changes-0", false)] {
            let (fake, context, openers) = open(label).await;
            let service = context.service();
            fake.manager.close(service).await.unwrap();
            let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
            let listen = "listen: \"127.0.0.1:18080\"\n";
            let other = if listens { listen.replace("18080", &port.to_string()) } else { String::new() };
            let config = TestHome::CONFIG.replace(listen, &other);
            let config = if listens { config } else { config.replace("protocol: http\n", "") };
            service.set_config(&config).unwrap();
            service.update_holdings(|holdings| holdings.opener = Some(Kind::Resident)).unwrap();
            let resident = Opener::Resident(Client::new(context.store.clone()));
            change_list(&context.store, |open| { open.insert("web".into(), Default::default()); }).await.unwrap();
            let host = Host::new(context.store.clone(), Default::default(), crate::service::driver::LIMITS);
            let process = tokio::spawn(host.serve(false, CancellationToken::new()));
            let spec = service.spec().unwrap().unwrap();
            resident.wake(service).await.unwrap();
            let settings = admission::recorded(service).unwrap();
            let systemd = openers.choose(&context.store, None).await.unwrap();
            let is_bound = || std::net::TcpListener::bind(("127.0.0.1", port)).is_err();
            assert_eq!(is_bound(), listens);

            open_address(&context, &openers, &systemd, &spec, &settings).await.unwrap();
            assert!(fake.is_open() && !is_bound(), "{label}");
            assert!(matches!(resident.seen(service, &spec).await.unwrap(), Seen::Closed));
            assert_eq!(service.holdings().unwrap().unwrap().opener, Some(Kind::Systemd));
            assert!(process.await.unwrap().unwrap(), "it had no other service");
            // The engine of this home is not there, which the end tells last.
            end(&context, &openers, &CancellationToken::new()).await.err().unwrap();
            assert!(!fake.is_open() && fake.files().is_empty(), "{label}");
        }
    }

    /// The resident process has `web` open, and there is a user manager since: the
    /// opener that the next start takes, by what the process says of its run.
    #[tokio::test]
    async fn only_a_service_without_a_run_is_moved() {
        let (_fake, context, openers) = open("s-moves").await;
        let (service, store) = (context.service(), context.store.clone());
        service.update_holdings(|holdings| holdings.opener = Some(Kind::Resident)).unwrap();
        change_list(&store, |open| { open.insert("web".into(), Default::default()); }).await.unwrap();
        let (own, path) = (service.version().unwrap(), store.root.join(".service-host.sock"));
        let life = store.try_lock(LockName::Host).unwrap().unwrap();
        let another = Some("another".to_owned());
        let cases = [
            // It sleeps, or it holds a failure: who comes then is answered at once.
            ("", None, Kind::Systemd),
            ("starting", None, Kind::Resident),
            ("starting", own.clone(), Kind::Resident),
            ("running", own.clone(), Kind::Resident),
            ("running", another, Kind::Resident),
            // Who comes now waits for the next run.
            ("stopping", own, Kind::Resident),
        ];
        let mut taken = Vec::new();
        for (state, version, _) in &cases {
            let report = driver::Report { state: (*state).into(), version: version.clone(), ..Default::default() };
            let shut = CancellationToken::new();
            let says = move |_| std::future::ready(Ok(serde_json::to_value(&report).unwrap()));
            let process = tokio::spawn(answers(Door::open(&path).unwrap(), 1, shut.clone(), says));
            taken.push((*state, version.clone(), who_opens(&context, &openers).await.unwrap().kind()));
            shut.cancel();
            process.await.unwrap();
        }
        assert_eq!(taken, cases);

        let silent = Door::open(&path).unwrap();
        assert_eq!(who_opens(&context, &openers).await.unwrap().kind(), Kind::Resident, "it does not answer");
        drop((silent, life));
        assert_eq!(who_opens(&context, &openers).await.unwrap().kind(), Kind::Systemd, "the process has ended");
    }

    /// `web` sleeps in the resident process, and there is a user manager since.
    async fn asleep_in_the_process(label: &str) -> (Bench, std::net::SocketAddr, Fake) {
        let mut bench = Bench::new(label).await;
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        let mut client = Client::new(bench.store.clone());
        // One that finds another one there.
        client.program = "/usr/bin/true".into();
        bench.openers = Openers { instead: Some(Opener::Resident(client)) };
        change_list(&bench.store, |open| { open.insert("web".into(), Default::default()); }).await.unwrap();
        let host = Host::new(bench.store.clone(), bench.engine.engines(), driver::LIMITS);
        tokio::spawn(host.serve(false, CancellationToken::new()));
        bench.open("web").await;
        let fake = Fake::new(&format!("{label}-u"), TestHome::CONFIG);
        bench.openers = Openers { instead: Some(Opener::Systemd(fake.manager.clone())) };
        (bench, web, fake)
    }
    async fn starts_to_run(bench: &Bench) {
        let service = bench.store.service("web").unwrap();
        let (spec, resident) = (service.spec().unwrap().unwrap(), Opener::Resident(Client::new(bench.store.clone())));
        let is_so = async || {
            let seen = resident.seen(service, &spec).await;
            matches!(seen, Ok(Seen::Open(Run::On(run))) if run.state == "starting")
        };
        until("starting", is_so).await;
    }
    fn stays_in_the_process(bench: &Bench, fake: &Fake) {
        let opener = bench.store.service("web").unwrap().holdings().unwrap().unwrap().opener;
        assert_eq!((opener, fake.files()), (Some(Kind::Resident), Vec::new()));
    }

    /// The run has the lifecycle lock until it is ready, and the start waits.
    #[tokio::test]
    async fn who_waits_for_a_wake_is_served_beside_a_start() {
        let (bench, web, fake) = asleep_in_the_process("s-wakes").await;
        bench.engine.fail("POST /containers/create", 1, When::Before, How::Hold);
        let asked = bench.engine.requests().len();
        let waits = tokio::spawn(client(web));
        let is_held = || bench.engine.requests()[asked..].iter().any(|request| request.starts_with("POST /containers/create"));
        until("the container is made", async || is_held()).await;
        starts_to_run(&bench).await;
        let mut start = std::pin::pin!(bench.start("web"));
        assert!(tokio::time::timeout(Duration::from_secs(1), &mut start).await.is_err(), "it did not wait");
        bench.engine.release();
        let (started, served) = tokio::join!(start, waits);
        served.unwrap().expect("the client was cut");
        assert!(!started.unwrap().launched);
        stays_in_the_process(&bench, &fake);
    }

    /// It slept when the start looked for its opener, and a client came before the
    /// start had the lock.
    #[tokio::test]
    async fn who_wakes_a_service_beside_a_start_is_served() {
        let (bench, web, fake) = asleep_in_the_process("s-woken").await;
        let held = bench.store.try_lock(LockName::Lifecycle("web".into())).unwrap().unwrap();
        let mut start = std::pin::pin!(bench.start("web"));
        assert!(tokio::time::timeout(Duration::from_secs(1), &mut start).await.is_err(), "it did not wait");
        let waits = tokio::spawn(client(web));
        starts_to_run(&bench).await;
        drop(held);
        let (started, served) = tokio::join!(start, waits);
        served.unwrap().expect("the client was cut");
        started.unwrap();
        stays_in_the_process(&bench, &fake);
    }

    /// A start that looked twice for its opener and still finds a run of the other kind.
    #[tokio::test]
    async fn a_run_that_a_connection_began_is_never_ended_by_a_start() {
        let (bench, web, fake) = asleep_in_the_process("s-twice").await;
        client(web).await.unwrap();
        let context = bench.context("web");
        let settings = admission::recorded(context.service()).unwrap();
        let systemd = Opener::Systemd(fake.manager.clone());
        let mut started = Started { launched: false, address: None, targets: Vec::new(), warnings: Vec::new() };
        let purpose = (Purpose::Start, LastStop::of(context.service()));
        let never = CancellationToken::new();
        let tried = bring_itself_up(&context, &bench.openers, &systemd, true, purpose, &settings, &mut started, &never).await;
        assert_eq!(tried.unwrap_err().code, "conflict");
        assert!(bench.container("web").0, "it was ended");
        client(web).await.unwrap();
        stays_in_the_process(&bench, &fake);
    }

    /// A target with `atLogin` that the opener of a start cannot have.
    #[tokio::test]
    async fn an_opener_that_cannot_open_it_leaves_an_address_as_it_was() {
        let (fake, context, openers) = open("s-login").await;
        let spec = Spec { at_login: true, ..context.service().spec().unwrap().unwrap() };
        let resident = Opener::Resident(Client::new(context.store.clone()));
        let settings = admission::recorded(context.service()).unwrap();
        let failure = open_address(&context, &openers, &resident, &spec, &settings).await.err().unwrap();
        assert_eq!(failure.code, "unsupportedOnPlatform", "{}", failure.message);
        assert!(fake.is_open(), "it was closed");
        assert_eq!(context.service().holdings().unwrap().unwrap().opener, Some(Kind::Systemd));
    }

    /// It can have connections. That it is slow does not say that it has not.
    #[tokio::test(start_paused = true)]
    async fn a_start_does_not_end_a_run_that_does_not_answer() {
        let (fake, context, openers) = open("s-silent").await;
        fake.set(|state| state.run = "active");
        let failure = start(&context, &openers).await.err().unwrap();
        assert_eq!(failure.code, "operationFailed", "{}", failure.message);
        assert!(failure.message.contains("nothing was changed"), "{}", failure.message);
        assert!(fake.is_open());
        assert_eq!(restarts(&fake), 0);

        let version = fake.web().version().unwrap().unwrap();
        let answers = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            fake.answers("running", version)
        };
        let (started, _running) = tokio::join!(start(&context, &openers), answers);
        assert!(!started.unwrap().launched);
        assert_eq!(restarts(&fake), 0);
    }

    /// One that ends, or waits to begin again, has nothing to lose.
    #[tokio::test(start_paused = true)]
    async fn a_start_takes_over_from_a_run_that_ends() {
        for run in ["deactivating", "activating"] {
            let (fake, context, openers) = open(&format!("s-{run}")).await;
            fake.set(|state| state.run = run);
            let service = context.service();
            let ready = async {
                until("restarted", async || restarts(&fake) == 1).await;
                let token = service.read::<Start>(Record::Start).unwrap().unwrap().token;
                let outcome = Outcome { token: Some(token), result: "ready".into(), ..Outcome::default() };
                service.write(Record::Outcome, &outcome).unwrap();
            };
            assert!(tokio::join!(start(&context, &openers), ready).0.unwrap().launched);
        }
    }

    /// systemctl takes longer than its 2 s on a busy computer.
    #[tokio::test(start_paused = true)]
    async fn a_look_that_fails_does_not_end_a_start() {
        let (fake, context, openers) = open("s-look").await;
        let (service, opener) = (context.service(), openers.instead.clone().unwrap());
        let spec = service.spec().unwrap().unwrap();
        service.write(Record::Start, &Start { schema_version: 1, token: "own".into(), opens: false }).unwrap();
        let cancel = CancellationToken::new();
        let answer = || answered(service, &opener, &spec, ("own", LastStop::of(service)), 0, &cancel);
        fake.set(|state| state.broken = (0..10_000).collect());
        let failure = answer().await.err().unwrap();
        assert!(failure.message.contains("did not answer in 180 s"), "{}", failure.message);
        assert!(failure.message.contains("Failed to connect to bus"), "{}", failure.message);
        let ready = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let outcome = Outcome { token: Some("own".into()), result: "ready".into(), ..Outcome::default() };
            service.write(Record::Outcome, &outcome).unwrap();
        };
        assert_eq!(tokio::join!(answer(), ready).0.unwrap().result, "ready");

        // Nor does it leave the address of a failed start open.
        let held = context.store.try_lock(LockName::Lifecycle("web".into())).unwrap().unwrap();
        let free = async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            fake.set(|state| state.broken.clear());
            drop(held);
        };
        let released = release(&context, &opener, &spec, "own", false);
        tokio::join!(released, free).0.unwrap();
        assert!(!fake.is_open() && service.read::<Start>(Record::Start).unwrap().is_none());
    }
}

fn failure(label: &str, outcome: Outcome) -> Failure {
    let home = TestHome::new(label);
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    refused(service, &service.spec().unwrap().unwrap(), &outcome, &output::mark(&service.dir().join("logs")))
}

/// A client of macOS reads the refusal itself in the details.
#[test]
fn a_refusal_has_the_measurement_as_its_details() {
    let refusal = json!({"admission": "refused"});
    let outcome = Outcome {
        result: "refused".into(),
        reason: Some("admission".into()),
        message: Some("no room".into()),
        refusal: Some(refusal.clone()),
        ..Outcome::default()
    };
    let failure = failure("s-refused", outcome);
    assert_eq!((failure.code.as_str(), failure.details), ("admissionRefused", Some(refusal)));
    assert!(failure.message.ends_with(": no room"), "{}", failure.message);
}

#[test]
fn a_failure_before_the_program_ran_has_no_output() {
    let outcome = Outcome {
        result: "failed".into(),
        reason: Some("prepare".into()),
        message: Some("no engine".into()),
        ..Outcome::default()
    };
    let failure = failure("s-failed", outcome);
    assert_eq!(failure.message, "service web did not answer: what it needs could not be prepared: no engine");
    let details = failure.details.unwrap();
    // Those of start_details in host/service/failure.c.
    let mut members = vec![
        "stage",
        "rolledBack",
        "previousRunning",
        "output",
        "waitedForPort",
        "listening",
        "exitCode",
        "exitSignal",
        "oom",
        "dataDiskNotRolledBack",
    ];
    let mut told: Vec<_> = details.as_object().unwrap().keys().collect();
    members.sort();
    told.sort();
    assert_eq!(told, members);
    assert_eq!((&details["output"], &details["waitedForPort"]), (&json!([]), &Value::Null));
}

/// Requirement 6.4.
#[test]
fn how_it_ended_is_told_as_far_as_the_engine_knows() {
    let force = "(ended by force, perhaps for lack of memory)";
    for (code, signal, out_of_memory, words) in [
        (3, None, None, "with exit code 3"),
        (143, Some(15), None, "with exit code 143 (perhaps by signal 15)"),
        (137, Some(9), None, &format!("with exit code 137 {force}")),
        (137, Some(9), Some(true), &format!("with exit code 137 {force}; while it ran, a process in its container")),
    ] {
        let failure = failure(&format!("s-end-{code}"), Outcome {
            result: "failed".into(),
            reason: Some("exited".into()),
            exit_code: Some(code),
            signal,
            out_of_memory,
            ..Outcome::default()
        });
        let begins = format!("service web did not answer: it ended by itself, {words}");
        assert!(failure.message.starts_with(&begins), "{}", failure.message);
        let details = failure.details.unwrap();
        assert_eq!((&details["exitCode"], &details["exitSignal"]), (&json!(code), &json!(signal)));
        // Never `false`: a kill for want of memory is not always seen.
        assert_eq!(details["oom"], json!(out_of_memory));
    }
}

#[test]
fn an_address_is_written_as_in_the_definition() {
    assert_eq!(address(&Listen { ipv6: false, port: 80 }), "127.0.0.1:80");
    assert_eq!(address(&Listen { ipv6: true, port: 80 }), "[::1]:80");
}

#[test]
fn a_start_gives_way_to_a_replacement_and_a_replacement_to_a_stop() {
    let home = TestHome::new("s-allowed");
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    // Whatever the clock did since the last one.
    let stopped_ms = Some(super::super::clock::wall_ms() + 3_600_000);
    service.update_operation(|operation| operation.stopped_ms = stopped_ms).unwrap();
    let code = |purpose| allowed(service, purpose).err().map(|failure| failure.code);
    for purpose in [Purpose::Start, Purpose::Replace { stopped_ms }, Purpose::Restore { stopped_ms }] {
        assert_eq!(code(purpose), None);
    }
    note(service, "vm stop", "stopping").unwrap();
    assert_eq!(code(Purpose::Start), None);
    assert_eq!(code(Purpose::Replace { stopped_ms }).as_deref(), Some("stopped"));
    assert_eq!(code(Purpose::Restore { stopped_ms }).as_deref(), Some("stopped"));
    let _replacing = home.store.try_lock(LockName::Replacing("web".into())).unwrap().unwrap();
    assert_eq!(code(Purpose::Start).as_deref(), Some("conflict"));
}
