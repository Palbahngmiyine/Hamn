use super::*;
use crate::service::{
    commands,
    fake_engine::{App, How, Image, When},
    policy::identity::Number,
    store::{Record, TestHome},
    switch::note,
    wake::bench::{Bench, client, until},
};
use futures_util::StreamExt;
use std::net::SocketAddr;

/// The limit for an answer, in ms. The version that has to answer does so in
/// a second, also on a computer that is busy.
const READY: u64 = 10_000;
const LONG: Duration = Duration::from_secs(600);
const SLEEPS: &str = "idleSeconds: 60";

/// `web` as version 7 and what a replacement of it needs.
struct Two {
    bench: Bench,
    web: SocketAddr,
    first: String,
    lines: &'static str,
}
impl Two {
    async fn new(label: &str, before: Before) -> Self {
        Self::with(label, before, SLEEPS).await
    }
    async fn with(label: &str, before: Before, lines: &'static str) -> Self {
        Self::of(Bench::within(label, READY).await, before, lines).await
    }
    async fn of(bench: Bench, before: Before, lines: &'static str) -> Self {
        let web = bench.register("web", &bench.app, lines).await;
        let spec = bench.store.service("web").unwrap().spec().unwrap().unwrap();
        bench.make("web", &spec).await;
        match before {
            Before::Awake => drop(bench.start("web").await.unwrap()),
            Before::Asleep => bench.open("web").await,
            Before::Stopped => {}
        }
        let first = bench.store.service("web").unwrap().config().unwrap().unwrap();
        Self { bench, web, first, lines }
    }
    fn service(&self) -> Service<'_> {
        self.bench.store.service("web").unwrap()
    }
    /// The bytes of config.yaml that this definition gets.
    fn text(&self, config: &str) -> String {
        Next::new(self.definition(config)).unwrap().config
    }
    /// A version of another image, whose program does as `app` says.
    fn version(&self, number: u32, app: App) -> String {
        let id = self.bench.engine.image(&format!("next-{number}"), Image { app, ..Image::default() });
        Bench::config(&id, self.web, number, self.lines)
    }
    /// `answers`: the program of the new version opens its port.
    async fn replace(&self, number: u32, answers: bool, within: Duration, cancel: &CancellationToken) -> Result<Went> {
        let after = answers.then_some(Duration::from_millis(500));
        self.turn(&self.version(number, App { ready_after: after, ..App::default() }), within, cancel).await
    }
    fn definition(&self, config: &str) -> Definition {
        Definition::parse_stored(wake::host(&self.bench.store), "web", config.as_bytes()).unwrap()
    }
    /// As `vm apply --start` has it when all is registered but config.yaml.
    async fn made(&self, config: &str) -> Site {
        let spec = spec::spec(&self.definition(config)).unwrap();
        if self.writes(&spec.number.to_string()).is_some() {
            return wake::site(&self.bench.context("web")).await.unwrap();
        }
        self.bench.make("web", &spec).await
    }
    async fn turn(&self, config: &str, within: Duration, cancel: &CancellationToken) -> Result<Went> {
        self.turn_at(&self.made(config).await, config, within, cancel).await
    }
    async fn turn_at(&self, site: &Site, config: &str, within: Duration, cancel: &CancellationToken) -> Result<Went> {
        let context = self.bench.context("web");
        let registration = context.store.try_lock(LockName::Registration)?.unwrap();
        let settings = admission::recorded(context.service())?;
        let until = Instant::now() + within;
        let next = self.definition(config);
        replace(&context, &self.bench.openers, site, next, &settings, &registration, until, cancel).await
    }
    /// The new version is written, and its run has prepared it.
    async fn begins(&self) {
        until("the new version", async || {
            let version = self.service().version().unwrap();
            self.bench.report("web").await.is_some_and(|report| {
                self.service().config().unwrap().as_ref() != Some(&self.first)
                    && report.state == "starting"
                    && report.version == version
            })
        })
        .await;
    }
    /// What the starts of the container with this number wrote into its root
    /// disk; `None`: there is no such container.
    fn writes(&self, number: &str) -> Option<Vec<String>> {
        let name = self.service().names().name(&Object::Service(Number::new(number).unwrap()));
        self.bench.engine.snapshot().containers.remove(&name).map(|(_, writes)| writes)
    }
    /// The number in config.yaml, and whether a container runs. No replacement
    /// is left, and nothing of another version.
    fn seen(&self) -> (String, bool) {
        let service = self.service();
        assert!(service.read::<Replacement>(Record::Replacement).unwrap().is_none());
        assert_eq!(service.holdings().unwrap().unwrap().containers.len(), 1, "a container is left");
        let ours = self.bench.engine.snapshot().containers;
        assert_eq!(ours.keys().filter(|name| name.contains(".service.")).count(), 1, "{ours:?}");
        (service.spec().unwrap().unwrap().number.to_string(), self.bench.container("web").0)
    }
    async fn limit(&self) -> i64 {
        let service = self.service();
        let name = service.names().name(&Object::Service(service.spec().unwrap().unwrap().number));
        self.bench.docker("web").await.container(&name).await.unwrap().unwrap().limits.memory >> 20
    }
    /// The process of `vm apply --start` is killed here; the run that it may have
    /// begun is another process and goes on.
    async fn killed_at(&self, config: &str, point: Point) {
        let never = CancellationToken::new();
        if point == Point::Starting {
            tokio::select! {
                _ = self.turn(config, LONG, &never) => panic!("it was not killed"),
                () = self.begins() => {}
            }
            return;
        }
        let context = self.bench.context("web");
        let _registration = context.store.try_lock(LockName::Registration).unwrap().unwrap();
        let _replacing = context.store.try_lock(LockName::Replacing("web".into())).unwrap().unwrap();
        let next = Next::new(self.definition(config)).unwrap();
        let site = self.made(config).await;
        let settings = admission::recorded(context.service()).unwrap();
        let (openers, until) = (&self.bench.openers, Instant::now() + LONG);
        let mut way = begin(&context, openers, &site, &next.spec, &settings, until, &never).await.unwrap();
        if point == Point::Written {
            way.stop(&context, openers, &next, &never).await.unwrap().unwrap();
        }
    }
}
/// Where a replacement ends without a word.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Point {
    /// Only the record is there; the old version still runs.
    Recorded,
    /// The old version is off, and config.yaml is the new one.
    Written,
    /// The new version is on its way up.
    Starting,
}
/// `rolledBack`, `previousRunning` and the failure, which says both as well.
fn back(went: Result<Went>) -> (bool, Option<bool>, Failure) {
    let Went::Back { rolled_back, previous_running, failure } = went.unwrap() else { panic!("it went forward") };
    let details = failure.details.as_ref().unwrap();
    assert_eq!((&details["rolledBack"], &details["previousRunning"]), (&rolled_back.into(), &previous_running.into()));
    (rolled_back, previous_running, failure)
}
fn forward(went: Result<Went>) -> Started {
    match went.unwrap() {
        Went::Forward(started) => started,
        Went::Back { failure, .. } => panic!("it went back: {failure:?}"),
    }
}

#[tokio::test]
async fn goes_back() {
    for (index, before) in [Before::Awake, Before::Asleep, Before::Stopped].into_iter().enumerate() {
        let two = Two::new(&format!("r-on-{index}"), before).await;
        let went = two.replace(8, true, LONG, &CancellationToken::new()).await.unwrap();
        assert!(matches!(went, Went::Forward(_)));
        assert_eq!(two.seen(), ("8".into(), true), "{before:?}");
        client(two.web).await.unwrap();

        let two = Two::new(&format!("r-back-{index}"), before).await;
        let went = two.replace(8, false, LONG, &CancellationToken::new()).await;
        let (rolled_back, previous_running, failure) = back(went);
        assert_eq!((rolled_back, previous_running), (true, Some(before != Before::Stopped)), "{}", failure.message);
        assert_eq!(failure.code, "operationFailed");
        assert_eq!(two.seen(), ("7".into(), before == Before::Awake), "{before:?}");
        assert_eq!(two.bench.report("web").await.is_some(), before != Before::Stopped, "{before:?}");
        assert_eq!(two.service().config().unwrap().unwrap(), two.first);
        let how = match before {
            Before::Awake => "is back and answers",
            Before::Asleep => "is back and waits for connections",
            Before::Stopped => "is back and stopped, as it was",
        };
        assert!(failure.message.ends_with(how), "{}", failure.message);
        if before != Before::Stopped {
            client(two.web).await.unwrap();
        }
    }
}

/// Only the limits differ: the same container, there and back.
#[tokio::test]
async fn limits_keep_contents() {
    let two = Two::new("r-limits", Before::Awake).await;
    let more = two.first.replace("memoryMiB: 128", "memoryMiB: 256");
    let first = two.writes("7").unwrap();
    forward(two.turn(&more, LONG, &CancellationToken::new()).await);
    assert_eq!((two.seen(), two.limit().await), (("7".into(), true), 256));
    let second = two.writes("7").unwrap();
    assert!(second.starts_with(&first) && second.len() > first.len(), "{first:?}, then {second:?}");

    // A start with 512 MiB does not answer; what it wrote stays all the same.
    two.bench.engine.app(App { ready_after: None, ..App::default() });
    let most = two.first.replace("memoryMiB: 128", "memoryMiB: 512");
    let mends = async {
        until("the limits are set", async || {
            two.limit().await == 512 && two.writes("7").unwrap().len() > second.len()
        })
        .await;
        two.bench.engine.app(App::default());
    };
    let never = CancellationToken::new();
    let (went, ()) = tokio::join!(two.turn(&most, LONG, &never), mends);
    assert_eq!(back(went).1, Some(true));
    assert_eq!((two.seen(), two.limit().await), (("7".into(), true), 256));
    let third = two.writes("7").unwrap();
    assert!(third.starts_with(&second) && third.len() == second.len() + 2, "{second:?}, then {third:?}");
    assert_eq!(two.service().config().unwrap().unwrap(), two.text(&more));
}

const KEY: &str = "idleSeconds: 60\nsecretEnv: [KEY]";
/// Only the value of a secret changes. The new container gets the new one, and
/// nobody else is told either of them.
#[tokio::test]
async fn secret_value() {
    let two = Two::with("r-secret", Before::Stopped, "idleSeconds: 60").await;
    let with = |number: u32, value: &str, app: App| {
        let text = two.version(number, app).replace(SLEEPS, KEY);
        format!("{text}  secrets: {{\"KEY\": \"{value}\"}}\n")
    };
    let never = CancellationToken::new();
    forward(two.turn(&with(8, "first-value", App::default()), LONG, &never).await);
    // The program also has the old one, from its data or its image.
    let prints = b"old first-value new second-value\n".to_vec();
    forward(two.turn(&with(9, "second-value", App::default()), LONG, &never).await);
    let given = || {
        let bodies = two.bench.engine.create_bodies();
        bodies.iter().rfind(|body| body["Env"].is_array()).unwrap()["Env"].to_string()
    };
    assert!(given().contains("KEY=second-value"), "{}", given());
    let silent = App { ready_after: None, prints: [&prints[..], b"third-value\n"].concat(), ..App::default() };
    let (_, _, failure) = back(two.turn(&with(10, "third-value", silent), LONG, &never).await);
    assert!(given().contains("KEY=third-value"), "{}", given());
    let told = format!("{failure:?}");
    assert_eq!(failure.details.unwrap()["output"], serde_json::json!(["old first-value new [redacted]", "[redacted]"]));
    assert!(!told.contains("second-value") && !told.contains("third-value"), "{told}");
}

/// Of the version that failed, and of no other.
#[tokio::test]
async fn failed_output() {
    let two = Two::new("r-output", Before::Stopped).await;
    let never = CancellationToken::new();
    let app = |line: &str| App { prints: format!("{line}\n").into_bytes(), ..App::default() };
    forward(two.turn(&two.version(8, app("I am 8")), LONG, &never).await);
    let config = two.version(9, App { exits_after: Some((Duration::ZERO, 3)), ready_after: None, ..app("I am 9") });
    let (_, previous_running, failure) = back(two.turn(&config, LONG, &never).await);
    let details = failure.details.unwrap();
    assert_eq!(previous_running, Some(true));
    assert_eq!(details["output"], serde_json::json!(["I am 9"]));
    assert_eq!((&details["stage"], &details["exitCode"]), (&"start".into(), &3.into()));
    // As `failure_notes` of the TUI, and a client of macOS, look for them.
    for member in ["waitedForPort", "listening", "exitSignal", "oom", "dataDiskNotRolledBack"] {
        assert!(details.get(member).is_some(), "{member} is missing in {details}");
    }
}

/// What the new version wrote to the data stays, and both answers say so.
#[tokio::test]
async fn data_is_not_rolled_back() {
    let two = Two::with("r-data", Before::Awake, "idleSeconds: 60\ndata: {mountPoint: /data, sizeGiB: 1}").await;
    let volume = two.service().names().name(&Object::Volume);
    let writes = || two.bench.engine.snapshot().volumes[&volume].clone();
    let never = CancellationToken::new();
    let before = writes();
    let (_, _, failure) = back(two.replace(8, false, LONG, &never).await);
    let details = failure.details.unwrap();
    assert_eq!(details["dataDiskNotRolledBack"], true);
    assert!(details["warnings"].to_string().contains(&volume), "{details}");
    // One line of the version that failed, one of the version that is back.
    assert_eq!(writes().len(), before.len() + 2);
    let started = forward(two.replace(9, true, LONG, &never).await);
    assert!(started.warnings.iter().any(|warning| warning.contains(&volume)), "{:?}", started.warnings);
    assert_eq!(writes().len(), before.len() + 3);
}

#[tokio::test]
async fn refused_stops_nothing() {
    let two = Two::new("r-fits", Before::Awake).await;
    let never = CancellationToken::new();
    let short = two.replace(8, true, Duration::from_secs(241), &never).await.err().unwrap();
    assert_eq!(short.code, "operationFailed");
    let details = short.details.unwrap();
    assert_eq!((&details["stage"], &details["rolledBack"]), (&"stop".into(), &Value::Null));
    two.bench.engine.info("MemTotal", (100_u64 << 20).into());
    let refused = two.replace(9, true, LONG, &never).await.err().unwrap();
    assert_eq!(
        (refused.code.as_str(), &refused.details.unwrap()["admission"]),
        ("admissionRefused", &"refused".into())
    );
    assert_eq!(two.service().config().unwrap().unwrap(), two.first);
    assert!(two.service().read::<Replacement>(Record::Replacement).unwrap().is_none());
    assert_eq!(two.bench.container("web"), (true, two.bench.container("web").1[..1].to_vec()));

    // A setting that nobody can use.
    let two = Two::new("r-wrong", Before::Awake).await;
    two.service().write(Record::Admission, &std::collections::BTreeMap::from([("HAMN_ADMISSION_MAX_CPUS", "many")])).unwrap();
    let context = two.bench.context("web");
    let site = wake::site(&context).await.unwrap();
    let lock = context.store.try_lock(LockName::Registration).unwrap().unwrap();
    let next = two.definition(&two.first.replace("memoryMiB: 128", "memoryMiB: 256"));
    let settings = admission::settings().unwrap();
    let until = Instant::now() + LONG;
    let wrong = replace(&context, &two.bench.openers, &site, next, &settings, &lock, until, &never).await;
    assert_eq!(wrong.err().unwrap().code, "recordInvalid");
    assert_eq!(two.bench.container("web").1.len(), 1);
    assert!(two.service().read::<Replacement>(Record::Replacement).unwrap().is_none());

    // The version that a left record names no longer fits beside the others.
    let two = Two::new("r-others", Before::Awake).await;
    let elsewhere = two.version(8, App::default()).replace(&two.web.to_string(), "127.0.0.1:1");
    two.killed_at(&elsewhere, Point::Written).await;
    two.bench.register("db", &two.bench.app, SLEEPS).await;
    let db = two.bench.store.service("db").unwrap();
    db.set_config(&Bench::config(&two.bench.app, two.web, 7, SLEEPS)).unwrap();
    let next = elsewhere.replace("root-8", "root-9");
    let failure = two.turn(&next, LONG, &never).await.err().unwrap();
    assert_eq!(failure.code, "conflict");
    assert!(failure.message.contains("nothing was stopped or changed"), "{}", failure.message);
    assert_eq!(two.service().config().unwrap().unwrap(), two.text(&elsewhere));
}

/// There is always room for the way back, or it says that there is none: then
/// the previous version is back all the same, and stopped.
#[tokio::test]
async fn no_room_on_the_way_back() {
    let two = Two::new("r-room", Before::Awake).await;
    let full = async {
        two.begins().await;
        two.bench.engine.info("MemTotal", (100_u64 << 20).into());
    };
    let never = CancellationToken::new();
    let (went, ()) = tokio::join!(two.replace(8, false, LONG, &never), full);
    let (rolled_back, previous_running, failure) = back(went);
    assert_eq!((rolled_back, previous_running, failure.code.as_str()), (true, Some(false), "operationFailed"));
    assert!(failure.message.contains("has no room for it now; use vm start"), "{}", failure.message);
    assert_eq!(two.seen(), ("7".into(), false));
    assert!(two.bench.report("web").await.is_none());
}

/// It never sleeps and did not answer before either: it is tried again, and
/// nobody waits for it.
#[tokio::test]
async fn one_that_did_not_answer_before_is_back_and_starts() {
    let two = Two::with("r-never", Before::Stopped, "").await;
    two.bench.engine.app(App { ready_after: None, ..App::default() });
    two.bench.open("web").await;
    two.bench.begins("web").await;
    let went = two.replace(8, false, LONG, &CancellationToken::new()).await;
    let (rolled_back, previous_running, failure) = back(went);
    assert_eq!((rolled_back, previous_running, failure.code.as_str()), (true, None, "operationFailed"));
    assert!(two.bench.report("web").await.is_some(), "its address is closed");
    assert!(two.service().read::<Replacement>(Record::Replacement).unwrap().is_none());
    assert_eq!(two.service().config().unwrap().unwrap(), two.first);
    // And it comes when it can.
    two.bench.engine.app(App::default());
    until("it runs", async || two.bench.report("web").await.is_some_and(|report| report.state == "running")).await;
}

/// `vm stop` wins, whenever it comes: the previous version is back, and stopped.
#[tokio::test]
async fn stop_wins() {
    let never = CancellationToken::new();
    let two = Two::new("r-stop", Before::Awake).await;
    let stop = async {
        two.begins().await;
        two.bench.stop("web").await
    };
    let (went, stopped) = tokio::join!(two.replace(8, false, LONG, &never), stop);
    stopped.unwrap();
    let (rolled_back, previous_running, failure) = back(went);
    assert_eq!((rolled_back, previous_running, failure.code.as_str()), (true, Some(false), "operationFailed"));
    assert_eq!(two.seen(), ("7".into(), false));
    assert!(two.bench.report("web").await.is_none());

    // It has said what it wants and waits while the old version goes off.
    let two = Two::new("r-stop-off", Before::Awake).await;
    let made = two.service().holdings().unwrap().unwrap().containers["7"].id.clone();
    let ends = format!("POST /containers/{made}/stop");
    two.bench.engine.fail(&ends, 1, When::Before, How::Hold);
    let stop = async {
        until("the old version ends", async || {
            two.bench.engine.requests().iter().any(|request| request.starts_with(&ends))
        })
        .await;
        let stop = two.bench.stop("web");
        tokio::pin!(stop);
        let begun = until("the stop begins", async || two.service().operation().stopped_ms.is_some());
        tokio::select! { biased; done = &mut stop => return done, () = begun => {} }
        two.bench.engine.release();
        stop.await
    };
    let (went, stopped) = tokio::join!(two.replace(8, true, LONG, &never), stop);
    stopped.unwrap();
    let (rolled_back, previous_running, failure) = back(went);
    assert_eq!((rolled_back, previous_running, failure.code.as_str()), (true, Some(false), "operationFailed"));
    assert!(failure.message.contains("was stopped while it was being replaced"), "{}", failure.message);
    assert_eq!(failure.details.unwrap()["stage"], "stop");
    assert_eq!(two.seen(), ("7".into(), false));
    assert_eq!(two.writes("7").unwrap().len(), 1, "it was started again");

    // During the way back.
    let two = Two::new("r-stop-back", Before::Awake).await;
    let starts = two.writes("7").unwrap().len();
    let stop = async {
        until("the previous version is back", async || {
            two.service().operation().phase == "launched" && two.service().config().unwrap().as_ref() == Some(&two.first)
                && two.writes("8").is_some_and(|writes| !writes.is_empty())
        })
        .await;
        two.bench.stop("web").await
    };
    let (went, stopped) = tokio::join!(two.replace(8, false, LONG, &never), stop);
    stopped.unwrap();
    assert!(back(went).0);
    assert_eq!(two.seen(), ("7".into(), false));
    assert!(two.writes("7").unwrap().len() <= starts + 1);
    assert!(two.bench.report("web").await.is_none());
}

/// One that is under way when the replacement begins, and ends during it.
#[tokio::test]
async fn a_stop_that_came_before_wins() {
    let two = Two::new("r-stop-before", Before::Awake).await;
    let made = two.service().holdings().unwrap().unwrap().containers["7"].id.clone();
    let ends = format!("POST /containers/{made}/stop");
    two.bench.engine.fail(&ends, 1, When::Before, How::Hold);
    let went = async {
        until("the stop is under way", async || {
            two.bench.engine.requests().iter().any(|request| request.starts_with(&ends))
        })
        .await;
        let never = CancellationToken::new();
        let release = async {
            until("the replacement begins", async || {
                two.service().read::<Replacement>(Record::Replacement).unwrap().is_some()
            })
            .await;
            two.bench.engine.release();
        };
        tokio::join!(two.replace(8, true, LONG, &never), release).0
    };
    let (stopped, went) = tokio::join!(two.bench.stop("web"), went);
    stopped.unwrap();
    let (rolled_back, previous_running, failure) = back(went);
    assert_eq!((rolled_back, previous_running, failure.code.as_str()), (true, Some(false), "operationFailed"));
    assert_eq!(two.seen(), ("7".into(), false));
    assert_eq!((two.bench.report("web").await.is_none(), two.bench.busy()), (true, Vec::new()));
}

/// The clock was wrong at the last `vm stop`: that one does not count, and the
/// next one does.
#[tokio::test]
async fn an_earlier_stop_does_not_count() {
    let two = Two::new("r-clock", Before::Awake).await;
    let tomorrow = crate::service::clock::wall_ms() + 86_400_000;
    two.service().update_operation(|operation| operation.stopped_ms = Some(tomorrow)).unwrap();
    forward(two.replace(8, true, LONG, &CancellationToken::new()).await);
    let stop = async {
        until("version 9", async || two.service().spec().unwrap().unwrap().number.to_string() == "9").await;
        two.bench.stop("web").await.unwrap();
    };
    let never = CancellationToken::new();
    let (went, ()) = tokio::join!(two.replace(9, false, LONG, &never), stop);
    assert_eq!(back(went).1, Some(false));
    assert_eq!(two.seen(), ("8".into(), false));
}

/// Before anything is stopped nothing changes, and after that it leads back. At
/// each step: `every_request_may_fail`.
#[tokio::test]
async fn cancelled() {
    let two = Two::new("r-cancel", Before::Awake).await;
    let cancel = CancellationToken::new();
    let begun = async {
        two.begins().await;
        cancel.cancel();
    };
    let (went, ()) = tokio::join!(two.replace(8, false, LONG, &cancel), begun);
    let (rolled_back, previous_running, failure) = back(went);
    assert_eq!((rolled_back, previous_running, failure.code.as_str()), (true, Some(true), "cancelled"));
    assert_eq!(two.seen(), ("7".into(), true));
    let early = two.turn(&two.version(9, App::default()), LONG, &cancel).await.err().unwrap();
    assert_eq!(early.code, "cancelled");
    assert_eq!(two.service().config().unwrap().unwrap(), two.first);
    assert_eq!(two.writes("7").unwrap().len(), 2, "the old version was stopped");
}

#[tokio::test]
async fn second_is_refused() {
    let two = Two::new("r-second", Before::Awake).await;
    let _first = two.bench.store.try_lock(LockName::Replacing("web".into())).unwrap().unwrap();
    let failure = two.replace(8, true, LONG, &CancellationToken::new()).await.err().unwrap();
    assert_eq!(failure.code, "conflict");
    assert_eq!(two.service().config().unwrap().unwrap(), two.first);
    assert!(two.service().read::<Replacement>(Record::Replacement).unwrap().is_none());
    assert_eq!(two.bench.container("web").1.len(), 1);
}

#[tokio::test]
async fn start_does_not_wait() {
    let never = CancellationToken::new();
    let two = Two::new("r-start", Before::Awake).await;
    let start = async {
        two.begins().await;
        let begun = Instant::now();
        (two.bench.start("web").await, begun.elapsed())
    };
    let (went, (started, took)) = tokio::join!(two.replace(8, true, LONG, &never), start);
    assert_eq!(started.err().unwrap().code, "conflict");
    // The replacement itself takes longer: its version has 500 ms to wait.
    assert!(took < Duration::from_millis(400), "{took:?}");
    assert!(matches!(went.unwrap(), Went::Forward(_)));
    assert_eq!(two.seen(), ("8".into(), true));
}

/// A `vm stop` that comes on the way back and is killed before it stopped anything.
#[tokio::test]
async fn what_is_told_as_stopped_is_stopped() {
    let two = Two::new("r-stop-killed", Before::Awake).await;
    two.bench.engine.app(App { ready_after: Some(Duration::from_secs(1)), ..App::default() });
    let stop = async {
        two.begins().await;
        until("the way back", async || two.service().config().unwrap().as_ref() == Some(&two.first) && two.bench.container("web").0).await;
        note(two.service(), "vm stop", "stopping").unwrap();
    };
    let never = CancellationToken::new();
    let (went, ()) = tokio::join!(two.replace(8, false, LONG, &never), stop);
    let (_, previous_running, failure) = back(went);
    assert_eq!(previous_running, Some(false));
    assert!(failure.message.contains("is back and stopped, as vm stop asked"), "{}", failure.message);
    assert_eq!(two.seen(), ("7".into(), false));
    assert!(client(two.web).await.is_err(), "its address is open");
}

/// What a user can do after a `vm apply --start` was killed. The version that
/// answered last, with its container, is there until another one has answered.
async fn after_a_kill(point: Point, act: &str) {
    let what = format!("{point:?}, then {act}");
    let two = Two::new(&format!("r-{point:?}-{act}"), Before::Awake).await;
    let never = CancellationToken::new();
    let written = two.writes("7").unwrap();
    // What answers before the next command is another case: `a_connection_answers_too`.
    let ready_after = (act != "apply").then_some(Duration::from_secs(1));
    two.killed_at(&two.version(8, App { ready_after, ..App::default() }), point).await;
    let left = two.service().read::<Replacement>(Record::Replacement).unwrap().unwrap();
    assert_eq!(left.previous_config, two.first, "{what}");
    assert!(two.writes("7").unwrap().starts_with(&written) && two.writes("8").is_some(), "{what}");
    let present = if point == Point::Recorded { "7" } else { "8" };
    assert_eq!(two.service().spec().unwrap().unwrap().number.to_string(), present, "{what}");
    let context = two.bench.context("web");
    match act {
        "start" => {
            commands::start(&context, &two.bench.openers, &never).await.unwrap_or_else(|failure| panic!("{what}: {failure:?}"));
            assert_eq!(two.service().spec().unwrap().unwrap().number.to_string(), present, "{what}");
            client(two.web).await.unwrap();
            // It answered, so nothing leads back any more.
            assert_eq!(two.seen(), (present.into(), true), "{what}");
            if present == "7" {
                assert!(two.writes("7").unwrap().starts_with(&written), "{what}");
            }
        }
        "stop" => {
            two.bench.stop("web").await.unwrap();
            assert!(two.bench.busy().is_empty() && !two.bench.promised("web"), "{what}");
            assert!(two.bench.report("web").await.is_none(), "{what}");
            assert!(two.writes("7").unwrap().starts_with(&written) && two.writes("8").is_some(), "{what}");
            commands::start(&context, &two.bench.openers, &never).await.unwrap();
            client(two.web).await.unwrap();
            assert_eq!(two.seen(), (present.into(), true), "{what}");
        }
        "delete" => {
            commands::delete(&context, &two.bench.openers, false, &never).await.unwrap();
            assert!(two.bench.engine.snapshot().containers.is_empty(), "{what}");
            assert!(two.service().read::<Replacement>(Record::Replacement).unwrap().is_none(), "{what}");
        }
        "apply" => {
            // A version that fails leads back to the one that answered last, and
            // to the state that this one had.
            assert_eq!(back(two.replace(9, false, LONG, &never).await).1, Some(true), "{what}");
            assert_eq!(two.seen(), ("7".into(), true), "{what}");
            client(two.web).await.unwrap();
            assert!(two.writes("7").unwrap().starts_with(&written), "{what}");
        }
        _ => unreachable!(),
    }
}
#[tokio::test]
async fn interrupted() {
    let cases = [Point::Recorded, Point::Written, Point::Starting].into_iter().flat_map(|point| {
        ["start", "stop", "apply"].map(|act| after_a_kill(point, act))
    });
    futures_util::stream::iter(cases).buffer_unordered(9).collect::<Vec<_>>().await;
}
#[tokio::test]
async fn interrupted_and_deleted() {
    for point in [Point::Recorded, Point::Written, Point::Starting] {
        after_a_kill(point, "delete").await;
    }
}

/// The record says to which version and state the next failure leads, not what
/// the service had when that one began.
#[tokio::test]
async fn record_decides_the_way_back() {
    let never = CancellationToken::new();
    // `env` was interrupted, which needs a new container, and `memoryMiB` fails.
    let two = Two::new("r-env-mem", Before::Awake).await;
    let other = two.version(8, App { ready_after: None, ..App::default() });
    two.killed_at(&other, Point::Starting).await;
    let more = other.replace("memoryMiB: 128", "memoryMiB: 256");
    assert_eq!(back(two.turn(&more, LONG, &never).await).1, Some(true));
    assert_eq!((two.seen(), two.limit().await), (("7".into(), true), 128));
    assert_eq!(two.service().config().unwrap().unwrap(), two.first);

    // The reverse: the interrupted one has the old container with other limits.
    let two = Two::new("r-mem-env", Before::Awake).await;
    let more = two.first.replace("memoryMiB: 128", "memoryMiB: 256");
    two.bench.engine.app(App { ready_after: None, ..App::default() });
    two.killed_at(&more, Point::Starting).await;
    until("it starts", async || two.writes("7").unwrap().len() == 2).await;
    two.bench.engine.app(App::default());
    assert_eq!(back(two.replace(8, false, LONG, &never).await).1, Some(true));
    assert_eq!((two.seen(), two.limit().await), (("7".into(), true), 128));
    assert_eq!(two.service().config().unwrap().unwrap(), two.first);
}

/// The container that the record names is as good as new, and the one of the
/// version that never answered goes.
#[tokio::test]
async fn previous_container_is_used() {
    let two = Two::new("r-previous", Before::Awake).await;
    let written = two.writes("7").unwrap();
    two.killed_at(&two.version(8, App { ready_after: None, ..App::default() }), Point::Starting).await;
    let created = two.bench.engine.create_bodies().len();
    forward(two.turn(&two.first, LONG, &CancellationToken::new()).await);
    assert_eq!(two.seen(), ("7".into(), true));
    assert!(two.writes("7").unwrap().starts_with(&written));
    let names = two.bench.engine.create_bodies().split_off(created);
    assert!(names.iter().all(|body| body["Image"] != serde_json::json!(two.bench.app)), "it was made again");
}

/// A definition that is registered and never answered is a replacement all the
/// same; the record of the present version is none.
#[tokio::test]
async fn the_same_definition_again() {
    let two = Two::new("r-same", Before::Awake).await;
    assert!(!is_left(two.service()).unwrap());
    let next = two.version(8, App { ready_after: None, ..App::default() });
    two.killed_at(&next, Point::Recorded).await;
    assert!(!is_left(two.service()).unwrap());
    assert!(two.service().read::<Replacement>(Record::Replacement).unwrap().is_none());
    two.killed_at(&next, Point::Written).await;
    assert!(is_left(two.service()).unwrap());
    assert_eq!(back(two.turn(&next, LONG, &CancellationToken::new()).await).1, Some(true));
    assert_eq!(two.seen(), ("7".into(), true));
}

/// Killed after config.yaml was written. The version to go back to is the last
/// one that answered, also when only a connection woke it.
#[tokio::test]
async fn a_connection_answers_too() {
    for (label, answered) in [("r-left", false), ("r-left-on", true)] {
        let two = Two::new(label, Before::Stopped).await;
        let service = two.bench.store.service("web").unwrap();
        let record = Replacement { schema_version: 1, previous_config: two.first.clone(), was_stopped: false };
        service.write(Record::Replacement, &record).unwrap();
        service.set_config(&Bench::config(&two.bench.app, two.web, 8, "idleSeconds: 60")).unwrap();
        two.bench.make("web", &service.spec().unwrap().unwrap()).await;
        if answered {
            two.bench.open("web").await;
            client(two.web).await.unwrap();
        }
        let went = two.replace(9, false, LONG, &CancellationToken::new()).await;
        // It was not stopped before the replacement that was killed.
        assert_eq!(back(went).1, Some(true));
        assert_eq!(two.seen(), (if answered { "8" } else { "7" }.into(), true));
    }
}

/// The interrupted replacement had opened a service that was stopped, and
/// nobody else wanted it: it is stopped again.
#[tokio::test]
async fn what_a_killed_replacement_opened_is_stopped_again() {
    let two = Two::new("r-opened", Before::Stopped).await;
    two.killed_at(&two.version(8, App { ready_after: None, ..App::default() }), Point::Starting).await;
    assert_eq!(back(two.replace(9, false, LONG, &CancellationToken::new()).await).1, Some(false));
    assert_eq!(two.seen(), ("7".into(), false));
    assert!(two.bench.report("web").await.is_none());
}

/// By the table of `state_recorded` in host/service/replace.c.
#[test]
fn the_state_that_a_left_version_gets_back() {
    use Before::{Asleep, Awake, Stopped};
    for (was_stopped, wish, now, expected) in [
        (false, Some(Stopped), Stopped, Stopped),
        (false, Some(Stopped), Awake, Awake),
        (false, None, Stopped, Awake),
        (false, None, Asleep, Awake),
        (false, Some(Awake), Stopped, Awake),
        (true, None, Awake, Stopped),
        (true, None, Asleep, Stopped),
        (true, Some(Asleep), Stopped, Stopped),
        (true, Some(Asleep), Awake, Asleep),
        (true, Some(Awake), Asleep, Awake),
        (true, Some(Stopped), Asleep, Awake),
        (true, Some(Stopped), Stopped, Stopped),
    ] {
        assert_eq!(state_recorded(was_stopped, wish, now), expected, "{was_stopped} {wish:?} {now:?}");
    }
}
#[test]
fn a_wish_is_what_a_command_of_the_user_reached() {
    let home = TestHome::new("r-wish");
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    let after = |operation: &str, phase: &str, status: &str| {
        note(service, operation, phase).unwrap();
        service.update_operation(|record| record.status = status.into()).unwrap();
        wish(&service.operation())
    };
    assert_eq!(after("vm start", "launched", "running"), None);
    assert_eq!(after("vm start", "launched", "failed"), None);
    assert_eq!(after("vm start", "launched", "completed"), Some(Before::Awake));
    assert_eq!(after("vm start", "registered", "completed"), Some(Before::Asleep));
    assert_eq!(after("vm stop", "stopping", "running"), Some(Before::Stopped));
    assert_eq!(after("vm reset", "stopped", "completed"), Some(Before::Stopped));
    assert_eq!(after("vm apply", "launched", "completed"), None);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
    /// The engine fails it: without its effect, without an answer, with 500.
    Lost,
    Unanswered,
    Refused,
    /// The command is killed, cancelled, or has a `vm stop` beside it.
    Killed,
    Cancelled,
    Stopped,
}
const WAYS: [Way; 6] = [Way::Lost, Way::Unanswered, Way::Refused, Way::Killed, Way::Cancelled, Way::Stopped];

/// Each request of a replacement in turn, from its beginning. Whatever comes of
/// it: config.yaml is one of the two versions, the container of the old one keeps
/// its contents until the new one has answered, `vm stop` leaves nothing, and the
/// next replacement succeeds.
async fn one_fails(flow: Flow, nth: usize, way: Way) {
    let shown = format!("{flow:?}, request {nth}, {way:?}");
    let (two, site, next) = flow.prepare(&format!("r-{}-{nth}-{}", flow as usize, way as usize)).await;
    let (engine, cancel) = (&two.bench.engine, CancellationToken::new());
    let written = two.writes("7").unwrap();
    match way {
        Way::Lost => engine.fail("", nth, When::Before, How::Drop),
        Way::Unanswered => engine.fail("", nth, When::After, How::Drop),
        Way::Refused => engine.fail("", nth, When::Before, How::Status(500, "no")),
        _ => {}
    }
    let before = engine.requests().len();
    let come = until("the request", async || {
        engine.requests().len() >= before + nth && two.service().is_being_replaced().unwrap()
    });
    let mut run = Box::pin(flow.run(&two, &site, &next, &cancel));
    let went = match way {
        Way::Killed => {
            let went = tokio::select! { went = &mut run => Some(went), () = come => None };
            drop(run);
            went
        }
        Way::Cancelled => Some(tokio::select! { went = &mut run => went, () = come => { cancel.cancel(); run.await } }),
        Way::Stopped => Some(tokio::select! {
            went = &mut run => went,
            () = come => {
                let (went, stopped) = tokio::join!(run, two.bench.stop("web"));
                stopped.unwrap_or_else(|failure| panic!("{shown}: {failure:?}"));
                assert!(two.bench.report("web").await.is_none(), "{shown}: vm stop did not win");
                assert!(engine.snapshot().containers.values().all(|(running, _)| !running), "{shown}");
                went
            }
        }),
        _ => Some(run.await),
    };
    let config = two.service().config().unwrap().unwrap();
    assert!(config == two.first || config == two.text(&next), "{shown}");
    let left = two.service().read::<Replacement>(Record::Replacement).unwrap();
    match &went {
        Some(Err(_)) => assert_eq!((&config, left.is_none()), (&two.first, true), "{shown}: something changed"),
        Some(Ok(Went::Forward(_))) => assert!(config == two.text(&next) && left.is_none(), "{shown}"),
        Some(Ok(Went::Back { rolled_back: true, failure, .. })) => {
            assert!(config == two.first && left.is_none(), "{shown}");
            // One that failed by itself is on its way back, which goes on.
            let is_cancelled = way == Way::Cancelled && !matches!(flow, Flow::BackToTheOldContainer);
            assert!(!is_cancelled || failure.code == "cancelled", "{shown}: {failure:?}");
        }
        Some(Ok(Went::Back { failure, .. })) => {
            assert!(left.is_some() && failure.code == "outcomeUnknown", "{shown}: {failure:?}");
            assert!(!matches!(way, Way::Cancelled | Way::Stopped), "{shown}: {failure:?}");
        }
        None => {}
    }
    if config == two.first || left.is_some() {
        assert!(two.writes("7").is_some_and(|now| now.starts_with(&written)), "{shown}: the contents are lost");
    }
    engine.mend();
    engine.app(App::default());
    two.bench.stop("web").await.unwrap_or_else(|failure| panic!("{shown}: {failure:?}"));
    assert_eq!((two.bench.busy(), two.bench.promised("web")), (Vec::new(), false), "{shown}");
    assert!(two.bench.report("web").await.is_none(), "{shown}");
    match two.replace(9, true, LONG, &CancellationToken::new()).await {
        Ok(Went::Forward(_)) => {}
        Ok(Went::Back { failure, .. }) | Err(failure) => panic!("{shown}: {failure:?}"),
    }
    assert_eq!(two.seen(), ("9".into(), true), "{shown}");
    client(two.web).await.unwrap();
    // Its host lives as long as the service is open, and a thousand cases follow.
    two.bench.stop("web").await.unwrap();
}
#[derive(Clone, Copy, Debug)]
enum Flow {
    NewContainer,
    Limits,
    BackToTheOldContainer,
    BackToTheOldLimits,
}
impl Flow {
    /// The new version is registered and its container is there.
    async fn prepare(self, label: &str) -> (Two, Site, String) {
        let two = Two::of(Bench::within(label, READY).await, Before::Awake, SLEEPS).await;
        let next = match self {
            Self::NewContainer => two.version(8, App::default()),
            Self::BackToTheOldContainer => {
                two.version(8, App { ready_after: None, exits_after: Some((Duration::ZERO, 1)), ..App::default() })
            }
            Self::Limits | Self::BackToTheOldLimits => two.first.replace("memoryMiB: 128", "memoryMiB: 256"),
        };
        let site = two.made(&next).await;
        (two, site, next)
    }
    async fn run(self, two: &Two, site: &Site, next: &str, cancel: &CancellationToken) -> Result<Went> {
        let turn = two.turn_at(site, next, LONG, cancel);
        if !matches!(self, Self::BackToTheOldLimits) {
            return turn.await;
        }
        // The old container cannot fail in one version and answer in the other.
        tokio::pin!(turn);
        tokio::select! { went = &mut turn => return went, () = two.begins() => cancel.cancel() }
        turn.await
    }
}
/// Every request with each of these ways, by its number.
fn all_fail(ways: impl Fn(usize) -> Vec<Way>) {
    let run = || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut cases = Vec::new();
    for flow in [Flow::NewContainer, Flow::Limits, Flow::BackToTheOldContainer, Flow::BackToTheOldLimits] {
        let (begins, requests) = run().block_on(async {
            let (two, site, next) = flow.prepare(&format!("r-count-{}-{}", flow as usize, ways(1).len())).await;
            let number = spec::spec(&two.definition(&next)).unwrap().number.to_string();
            let id = two.service().holdings().unwrap().unwrap().containers[&number].id.clone();
            let before = two.bench.engine.requests().len();
            flow.run(&two, &site, &next, &CancellationToken::new()).await.unwrap();
            let requests = two.bench.engine.requests().split_off(before);
            let starts = format!("POST /containers/{id}/start");
            (requests.iter().position(|request| request.starts_with(&starts)).unwrap(), requests.len())
        });
        // Until the new version starts all flows are the same.
        let from = if matches!(flow, Flow::NewContainer) { 1 } else { begins };
        assert!(requests > from + 5 && requests > 50, "{flow:?}: {requests} requests, from {from}");
        cases.extend((from..=requests).flat_map(|nth| ways(nth).into_iter().map(move |way| (flow, nth, way))));
    }
    // The records are synchronous files, for which one thread would wait.
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism().map_or(1, |count| count.get().min(4));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                let worker = async || {
                    while let Some((flow, nth, way)) = cases.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                        one_fails(*flow, *nth, *way).await;
                    }
                };
                run().block_on(async { tokio::join!(worker(), worker(), worker(), worker()) });
            });
        }
    });
}
#[test]
fn every_request_may_fail() {
    all_fail(|nth| vec![WAYS[nth % WAYS.len()]]);
}
/// Six times as many cases, each with some hundred synchronous writes.
#[test]
#[ignore = "takes minutes; for a change of a replacement"]
fn every_request_may_fail_in_every_way() {
    all_fail(|_| WAYS.to_vec());
}

fn number(service: Service<'_>) -> String {
    let record = service.read::<Replacement>(Record::Replacement).unwrap().unwrap();
    wake::previous(service, &record).unwrap().number.to_string()
}

#[test]
fn the_record_keeps_the_version_that_answered_last() {
    let home = TestHome::new("r-remember");
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    remember(service, false).unwrap();
    assert_eq!(number(service), "7");
    // Killed after the next version was written, which never answered.
    service.set_config(&TestHome::CONFIG.replace("root-7", "root-8")).unwrap();
    remember(service, false).unwrap();
    assert_eq!(number(service), "7");
    // It answered since, so it is the one to come back to.
    service.note_answer(&service.version().unwrap().unwrap()).unwrap();
    remember(service, false).unwrap();
    assert_eq!(number(service), "8");
}

/// Another service took the address since the present version was registered.
#[test]
fn a_version_that_could_not_come_back_is_found_before_anything_stops() {
    let home = TestHome::new("r-back");
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    can_come_back(service).unwrap();
    home.add("db", TestHome::CONFIG);
    let failure = can_come_back(service).unwrap_err();
    assert_eq!(failure.code, "conflict");
    assert!(failure.message.starts_with("the present version could not come back: "), "{}", failure.message);
    assert_eq!(can_come_back(home.store.service("other").unwrap()).unwrap_err().code, "notFound");
}
