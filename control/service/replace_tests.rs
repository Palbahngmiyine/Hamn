use super::*;
use crate::service::{
    fake_engine::{App, Image},
    store::{Record, TestHome},
    wake::bench::{Bench, HURRY, client, until},
};
use std::net::SocketAddr;

const LONG: Duration = Duration::from_secs(600);

/// `web` as version 7 and what a replacement by version 8 needs.
struct Two {
    bench: Bench,
    web: SocketAddr,
    first: String,
}
impl Two {
    async fn new(label: &str, before: Before) -> Self {
        let bench = Bench::within(label, HURRY).await;
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        match before {
            Before::Awake => drop(bench.start("web").await.unwrap()),
            Before::Asleep => bench.open("web").await,
            Before::Stopped => {}
        }
        let first = bench.store.service("web").unwrap().config().unwrap().unwrap();
        Self { bench, web, first }
    }
    /// `answers`: the program of the new version opens its port.
    async fn replace(&self, number: u32, answers: bool, within: Duration, cancel: &CancellationToken) -> Result<Went> {
        let after = answers.then_some(Duration::from_millis(500));
        let image = Image { app: App { ready_after: after, ..App::default() }, ..Image::default() };
        let id = self.bench.engine.image("next", image);
        let text = Bench::config(&id, self.web, number, "idleSeconds: 60");
        let context = self.bench.context("web");
        let next = || Definition::parse_stored(wake::host(&context.store), "web", text.as_bytes()).unwrap();
        let registration = context.store.try_lock(LockName::Registration)?.unwrap();
        let site = self.bench.make("web", &spec::spec(&next()).unwrap()).await;
        let settings = admission::recorded(context.service())?;
        let until = Instant::now() + within;
        replace(&context, &self.bench.openers, &site, next(), &settings, &registration, until, cancel).await
    }
    /// The new version is written, and its run has prepared it.
    async fn begins(&self) {
        let service = self.bench.store.service("web").unwrap();
        until("the new version", async || {
            let version = service.version().unwrap();
            self.bench.report("web").await.is_some_and(|report| {
                service.config().unwrap().as_ref() != Some(&self.first)
                    && report.state == "starting"
                    && report.version == version
            })
        })
        .await;
    }
    /// The number in config.yaml, and whether a container runs.
    fn seen(&self) -> (String, bool) {
        let service = self.bench.store.service("web").unwrap();
        assert!(service.read::<Replacement>(Record::Replacement).unwrap().is_none());
        assert_eq!(service.holdings().unwrap().unwrap().containers.len(), 1, "a container is left");
        (service.spec().unwrap().unwrap().number.to_string(), self.bench.container("web").0)
    }
}

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
#[tokio::test]
async fn forward_and_back() {
    for (index, before) in [Before::Awake, Before::Asleep, Before::Stopped].into_iter().enumerate() {
        let two = Two::new(&format!("r-on-{index}"), before).await;
        let went = two.replace(8, true, LONG, &CancellationToken::new()).await.unwrap();
        assert!(matches!(went, Went::Forward(_)));
        assert_eq!(two.seen(), ("8".into(), true), "{before:?}");
        client(two.web).await.unwrap();

        let two = Two::new(&format!("r-back-{index}"), before).await;
        let went = two.replace(8, false, LONG, &CancellationToken::new()).await.unwrap();
        let Went::Back { rolled_back, previous_running, failure } = went else { panic!("{before:?}") };
        assert_eq!((rolled_back, previous_running), (true, Some(before != Before::Stopped)));
        assert_eq!(failure.code, "operationFailed");
        assert_eq!(two.seen(), ("7".into(), before == Before::Awake), "{before:?}");
        assert_eq!(two.bench.report("web").await.is_some(), before != Before::Stopped, "{before:?}");
        let service = two.bench.store.service("web").unwrap();
        assert_eq!(service.config().unwrap().unwrap(), two.first);
    }
}

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
#[tokio::test]
async fn one_that_does_not_fit_or_has_no_time_stops_nothing() {
    let two = Two::new("r-fits", Before::Awake).await;
    let never = CancellationToken::new();
    let short = two.replace(8, true, Duration::from_secs(241), &never).await.err().unwrap();
    assert_eq!(short.code, "operationFailed");
    two.bench.engine.info("MemTotal", (100_u64 << 20).into());
    let refused = two.replace(9, true, LONG, &never).await.err().unwrap();
    assert_eq!(
        (refused.code.as_str(), &refused.details.unwrap()["admission"]),
        ("admissionRefused", &"refused".into())
    );
    assert_eq!(two.bench.store.service("web").unwrap().config().unwrap().unwrap(), two.first);
    assert_eq!(two.bench.container("web"), (true, two.bench.container("web").1[..1].to_vec()));
}

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
#[tokio::test]
async fn what_comes_during_a_replacement() {
    // `vm stop` wins, a cancel leads back, and `vm start` is told to wait.
    let never = CancellationToken::new();
    let two = Two::new("r-stop", Before::Awake).await;
    let stop = async {
        two.begins().await;
        two.bench.stop("web").await
    };
    let (went, stopped) = tokio::join!(two.replace(8, false, LONG, &never), stop);
    stopped.unwrap();
    assert!(matches!(went.unwrap(), Went::Back { rolled_back: true, previous_running: Some(false), .. }));
    assert_eq!(two.seen(), ("7".into(), false));
    assert!(two.bench.report("web").await.is_none());

    let two = Two::new("r-cancel", Before::Awake).await;
    let cancel = CancellationToken::new();
    let cancelled = async {
        two.begins().await;
        cancel.cancel();
    };
    let (went, ()) = tokio::join!(two.replace(8, false, LONG, &cancel), cancelled);
    let Went::Back { rolled_back, previous_running, failure } = went.unwrap() else { panic!("it went forward") };
    assert_eq!((rolled_back, previous_running, failure.code.as_str()), (true, Some(true), "cancelled"));
    assert_eq!(two.seen(), ("7".into(), true));

    let two = Two::new("r-start", Before::Awake).await;
    let start = async {
        two.begins().await;
        two.bench.start("web").await
    };
    let (went, started) = tokio::join!(two.replace(8, true, LONG, &never), start);
    assert_eq!(started.err().unwrap().code, "conflict");
    assert!(matches!(went.unwrap(), Went::Forward(_)));
    assert_eq!(two.seen(), ("8".into(), true));
}

/// Killed after config.yaml was written. The version to go back to is the last
/// one that answered.
#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
#[tokio::test]
async fn left_replacement() {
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
        let went = two.replace(9, false, LONG, &CancellationToken::new()).await.unwrap();
        assert!(matches!(went, Went::Back { rolled_back: true, .. }));
        assert_eq!(two.seen().0, if answered { "8" } else { "7" });
    }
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
    assert_eq!(failure.code, "configurationInvalid");
    assert!(failure.message.starts_with("the present version could not come back: "), "{}", failure.message);
    assert_eq!(can_come_back(home.store.service("other").unwrap()).unwrap_err().code, "notFound");
}
