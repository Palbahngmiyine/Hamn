use super::*;
use crate::service::{
    fake_engine::{App, FakeEngine, How, When},
    policy::identity::Object,
    store::{Outcome, TestHome},
    switch::{self, Purpose},
    wake::{
        self,
        bench::{Bench, client, until},
    },
};
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const IDLE: &str = "idleSeconds: 60";

/// What a helper reads there: the kernel, and its available memory.
fn has(engine: &FakeEngine, boot_id: &str, available_mib: u64) {
    engine.says("machine", &format!("boot_id {boot_id}\nmem_available_kib {}\n", available_mib << 10), Some(0));
}
const HERE: &str = "00000000-0000-4000-8000-000000000001";
const THERE: &str = "00000000-0000-4000-8000-000000000002";

fn total(engine: &FakeEngine, mib: u64) {
    engine.info("MemTotal", (mib << 20).into());
}
fn uses(engine: &FakeEngine, mib: u64) {
    engine.app(App { used_bytes: mib << 20, ..App::default() });
}
/// Asks for a start of `name` and promises nothing.
async fn asked(bench: &Bench, name: &str) -> Result<std::result::Result<(), Value>> {
    let context = bench.context(name);
    let site = wake::site(&context).await?;
    let spec = context.service().spec()?.unwrap();
    Ok(promise(&context.engines, context.service(), &site, &spec).await?.map(drop))
}
fn container(bench: &Bench, name: &str) -> String {
    bench.store.service(name).unwrap().holdings().unwrap().unwrap().containers["7"].id.clone()
}
fn row(name: &str, memory_mib: u64, verified: bool) -> Value {
    json!({"name": name, "memoryMiB": memory_mib, "verified": verified})
}

fn texts(name: &str, text: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(name.to_owned(), text.to_owned())])
}

/// A limit that nothing measures would never refuse (13.19).
#[test]
fn a_setting_that_the_system_cannot_measure_is_refused() {
    let code = |name, text, system| parse(texts(name, text), system).err().map(|failure| failure.code);
    let invalid = Some("invalidRequest".to_owned());
    for system in [System::Linux, System::Windows] {
        assert_eq!(code(NAMES[0], "1024", system), None);
        assert_eq!(code(NAMES[0], "much", system), invalid);
        for (name, text) in [(NAMES[1], "warn"), (NAMES[2], "2"), (NAMES[3], "20")] {
            let asked = parse(texts(name, text), system).err().unwrap();
            assert_eq!(asked.code, "invalidRequest");
            assert!(asked.message.contains(name), "{}", asked.message);
        }
        assert_eq!(code(NAMES[1], "critical", system), None);
    }
}

#[test]
fn a_service_without_a_record_has_the_defaults() {
    let home = TestHome::new("m-default");
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    assert!(recorded(service).unwrap().texts.is_empty());
    let given = texts(NAMES[0], "1024");
    service.write(Record::Admission, &given).unwrap();
    let settings = recorded(service).unwrap();
    assert_eq!((settings.texts, settings.limits.memory_reserve_mib()), (given, 1024));
}

const NOTHING: Measured =
    Measured { total_mib: None, running_mib: None, pressure: None, left_mib: None, windows_left_mib: None };

fn judged(label: &str, measured: Measured) -> Verdict {
    let home = TestHome::new(label);
    home.add("web", TestHome::CONFIG);
    let spec = home.store.service("web").unwrap().spec().unwrap().unwrap();
    let limits = parse(texts(NAMES[0], "1024"), System::Linux).unwrap().limits;
    let running = [Row { name: "db".into(), memory_mib: Some(1000), verified: true }];
    decide("web", &spec, &limits, &measured, &running)
}

/// The members of `refusal_json` in host/core/admission.c, which the TUI reads.
#[test]
fn a_refusal_has_the_members_of_macos() {
    let fits = Measured {
        pressure: Some(accounting::Pressure::Normal),
        total_mib: Some(2152),
        running_mib: Some(1000),
        ..NOTHING
    };
    assert!(judged("m-fits", fits).is_ok());
    let full = Measured {
        pressure: Some(accounting::Pressure::Normal),
        total_mib: Some(2151),
        running_mib: Some(1000),
        ..NOTHING
    };
    let refusal = judged("m-full", full).unwrap_err();
    assert_eq!(
        refusal,
        json!({
            "admission": "refused",
            "profile": "web",
            "request": {"cpus": 1, "memoryMiB": 128},
            "reasons": ["memory"],
            "unread": ["loadAverage1m", "logicalCpus", "powerSource", "batteryPercent"],
            "measured": {
                "memoryPressure": "normal", "totalMemoryMiB": 2151, "runningMemoryMiB": 1000,
                "loadAverage1m": null, "logicalCpus": null, "powerSource": null, "batteryPercent": null,
            },
            "limits": {
                "memoryReserveMiB": 1024, "memoryPressure": "critical", "maxLoadPerCpu": null, "minBatteryPercent": 0,
            },
            "runningProfiles": [{"name": "db", "memoryMiB": 1000, "verified": true}],
        })
    );
    let sentence = sentence(&refusal);
    for part in ["1000 MiB", "128 MiB", "2151 MiB", "1024 MiB", "HAMN_ADMISSION_MEMORY_RESERVE_MIB", "db"] {
        assert!(sentence.contains(part), "{part} in {sentence}");
    }
}

#[test]
fn what_cannot_be_measured_refuses() {
    let refusal = judged("m-nothing", NOTHING).unwrap_err();
    assert_eq!(refusal["reasons"], json!(["measurementFailed"]));
    assert_eq!(refusal["unread"].as_array().unwrap().len(), 7);
    assert_eq!(sentence(&refusal), "its memory cannot be measured; running services: db");
}

#[tokio::test]
async fn a_service_that_does_not_fit_beside_another_is_refused() {
    let (bench, _web) = Bench::on("m-beside").await;
    let context = bench.context("db");
    bench.add("db", &bench.app, "idleSeconds: 60").await;
    let service = context.service();
    let spec = service.spec().unwrap().unwrap();
    for (total, fits) in [(256_u64, true), (255, false)] {
        bench.engine.info("MemTotal", (total << 20).into());
        let site = crate::service::wake::site(&context).await.unwrap();
        match promise(&context.engines, service, &site, &spec).await.unwrap() {
            Ok(promise) => {
                assert!(fits && bench.promised("db"));
                drop(promise);
            }
            Err(refusal) => {
                assert!(!fits);
                assert_eq!(refusal["runningProfiles"], json!([{"name": "web", "memoryMiB": 128, "verified": true}]));
            }
        }
        // A promise that nobody kept goes with it.
        assert!(!bench.promised("db"));
    }

    // What this engine says of its own counts, and no record of one.
    let web = bench.store.service("web").unwrap();
    let recorded = web.read::<On>(Record::On).unwrap().unwrap();
    std::fs::write(web.dir().join("service-on.json"), "{").unwrap();
    let site = crate::service::wake::site(&context).await.unwrap();
    let refusal = promise(&context.engines, service, &site, &spec).await.unwrap().err().unwrap();
    assert_eq!(refusal["runningProfiles"], json!([{"name": "web", "memoryMiB": 128, "verified": true}]));
    web.write(Record::On, &recorded).unwrap();

    // One on in another engine counts, also when the record of its holdings
    // cannot be read.
    bench.add("far", &bench.app, "idleSeconds: 60").await;
    bench.engine.info("MemTotal", (256_u64 << 20).into());
    let site = crate::service::wake::site(&context).await.unwrap();
    let far = bench.store.service("far").unwrap();
    let on = On {
        schema_version: 1,
        place: far.holdings().unwrap().unwrap().place,
        engine_id: "another".into(),
        memory_mib: 128,
        boot_id: site.kernel.boot_id.clone(),
        host_boot: boot().unwrap(),
    };
    far.write(Record::On, &on).unwrap();
    far.update_holdings(|holdings| holdings.engine_id = "another".into()).unwrap();
    for damaged in [false, true] {
        if damaged {
            std::fs::write(far.dir().join("service-engine.json"), "{").unwrap();
            assert!(far.recorded().is_err());
        }
        let refusal = promise(&context.engines, service, &site, &spec).await.unwrap().err().unwrap();
        assert_eq!(
            refusal["runningProfiles"],
            json!([
                {"name": "far", "memoryMiB": 128, "verified": false},
                {"name": "web", "memoryMiB": 128, "verified": true},
            ])
        );
    }
    // Nobody else can tell whether it is on.
    std::fs::write(far.dir().join("service-on.json"), "{").unwrap();
    let failure = promise(&context.engines, service, &site, &spec).await.err().unwrap();
    assert!(failure.message.contains("vm stop --profile far"), "{}", failure.message);
}

#[tokio::test]
async fn refused_is_answered_and_held() {
    let (bench, _web) = Bench::on("m-refused").await;
    let db = bench.add("db", &bench.app, IDLE).await;
    let service = bench.store.service("db").unwrap();
    let config = service.config().unwrap().unwrap().replace("protocol: tcp", "protocol: http");
    service.set_config(&config).unwrap();
    bench.open("db").await;
    total(&bench.engine, 255);

    let mut stream = tokio::net::TcpStream::connect(db).await.unwrap();
    stream.write_all(b"GET / HTTP/1.1\r\nHost: db\r\n\r\n").await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    assert!(answer.starts_with("HTTP/1.1 503 "), "{answer}");
    // Requirement 6.8: nothing of the computer or of another service.
    for part in ["web", "128", "255", "MiB", service.dir().to_str().unwrap()] {
        assert!(!answer.contains(part), "{part} in {answer}");
    }
    let outcome = bench.outcome("db").unwrap();
    assert_eq!((outcome.result.as_str(), outcome.reason.as_deref()), ("refused", Some("admission")));
    assert_eq!(outcome.refusal.unwrap()["reasons"], json!(["memory"]));
    assert!(outcome.message.unwrap().ends_with("running services: web"));
    assert_eq!((bench.container("db"), bench.promised("db")), ((false, Vec::new()), false));
    // The other one goes on, and its end makes room.
    assert!(bench.container("web").0);
    bench.stop("web").await.unwrap();
    until("db is awake", async || {
        let _ = client(db).await;
        bench.container("db").0
    })
    .await;
}

/// The first is held while the engine starts it: only then does it count.
async fn one_of(bench: &Bench, engine_of_web: &FakeEngine, [web, db]: [std::net::SocketAddr; 2]) {
    total(&bench.engine, 255);
    total(engine_of_web, 255);
    bench.open("web").await;
    bench.open("db").await;
    let start = format!("POST /containers/{}/start", container(bench, "web"));
    engine_of_web.fail(&start, 1, When::Before, How::Hold);
    let first = tokio::spawn(client(web));
    until("web is being started", async || engine_of_web.requests().iter().any(|one| one.starts_with(&start))).await;
    let second = tokio::spawn(client(db));
    // Prepared, and it would be judged now.
    let inspects = format!("GET /containers/{}/json", container(bench, "db"));
    until("db is prepared", async || bench.engine.requests().iter().any(|one| one.starts_with(&inspects))).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(bench.outcome("db").is_none(), "judged before web counts");
    engine_of_web.release();
    first.await.unwrap().unwrap();
    assert!(second.await.unwrap().is_err());
    let refusal = bench.outcome("db").unwrap().refusal.unwrap();
    assert_eq!((&refusal["reasons"], &refusal["runningProfiles"]), (&json!(["memory"]), &json!([row("web", 128, true)])));
    let web = container(bench, "web");
    assert!(bench.docker("web").await.container(&web).await.unwrap().unwrap().running);
    assert_eq!((bench.container("db").0, bench.promised("web"), bench.promised("db")), (false, true, false));
}

#[tokio::test]
async fn two_wake_one_fits() {
    let bench = Bench::new("m-two").await;
    let addresses = [bench.add("web", &bench.app, IDLE).await, bench.add("db", &bench.app, IDLE).await];
    one_of(&bench, &bench.engine, addresses).await;

    let second = FakeEngine::start().await;
    let bench = Bench::beside("m-two-engines", &second).await;
    let addresses = [bench.add_beside("web", &bench.app, IDLE).await, bench.add("db", &bench.app, IDLE).await];
    one_of(&bench, &second, addresses).await;
}

#[tokio::test]
async fn unused_share_counts() {
    let bench = Bench::new("m-unused").await;
    uses(&bench.engine, 8);
    bench.add("web", &bench.app, IDLE).await;
    bench.add("db", &bench.app, IDLE).await;
    bench.start("web").await.unwrap();
    // web may still take 120 MiB.
    for (available, fits) in [(248, true), (247, false)] {
        has(&bench.engine, HERE, available);
        let judged = asked(&bench, "db").await.unwrap();
        assert_eq!(judged.is_ok(), fits, "{available}");
        if let Err(refusal) = judged {
            assert_eq!(refusal["reasons"], json!(["memoryPressure"]));
        }
    }
}

/// After `vm apply` with another memoryMiB alone: neither the labels nor a
/// record nor the definition says what the container has.
#[tokio::test]
async fn sum_uses_applied_limits() {
    let (bench, _web) = Bench::on("m-applied").await;
    bench.add("db", &bench.app, IDLE).await;
    let abilities = bench.docker("web").await.describe().await.unwrap().info.abilities;
    let mut wanted = bench.store.service("web").unwrap().spec().unwrap().unwrap().wanted;
    wanted.memory_mib = 200;
    let limits = policy::resources::limits(&wanted, &abilities).unwrap().0;
    bench.docker("web").await.update(&container(&bench, "web"), &limits).await.unwrap();
    for (memory, fits) in [(328, true), (327, false)] {
        total(&bench.engine, memory);
        let judged = asked(&bench, "db").await.unwrap();
        assert_eq!(judged.is_ok(), fits, "{memory}");
        if let Err(refusal) = judged {
            assert_eq!(refusal["runningProfiles"], json!([row("web", 200, true)]));
        }
    }
}

/// `web`, which runs and uses `used`, is replaced by one of the same size.
async fn replaced(label: &str, used: u64, cases: [(u64, bool); 2]) {
    let bench = Bench::new(label).await;
    uses(&bench.engine, used);
    bench.add("web", &bench.app, IDLE).await;
    bench.start("web").await.unwrap();
    total(&bench.engine, 128);
    for (available, fits) in cases {
        has(&bench.engine, HERE, available);
        let context = bench.context("web");
        let site = wake::site(&context).await.unwrap();
        let (service, spec) = (context.service(), context.service().spec().unwrap().unwrap());
        let limits = recorded(service).unwrap().limits;
        let judged = look(&context.engines, service, &site, &spec, &limits).await.unwrap();
        assert_eq!(judged.is_ok(), fits, "{available} MiB beside {used}");
        if let Err(refusal) = judged {
            assert_eq!((&refusal["reasons"], &refusal["runningProfiles"]), (&json!(["memoryPressure"]), &json!([])));
        }
        // Nothing was promised, and the service has its own promise.
        assert!(bench.promised("web") && bench.container("web").0);
    }
}
#[tokio::test]
async fn replaced_use_is_given_back() {
    replaced("m-given", 100, [(28, true), (27, false)]).await;
}
#[tokio::test]
async fn same_size_fits() {
    replaced("m-same", 8, [(120, true), (119, false)]).await;
}

/// `far` is on in the second engine, and `db` is to start in the first.
async fn far_and_db(label: &str, second: &FakeEngine) -> Bench {
    let bench = Bench::beside(label, second).await;
    uses(second, 28);
    bench.add_beside("far", &bench.app, IDLE).await;
    bench.add("db", &bench.app, IDLE).await;
    bench.start("far").await.unwrap();
    bench
}

/// Requirement 13.3: an engine that is not needed refuses nothing by itself,
/// and its services count in full, as if they had used nothing.
#[tokio::test]
async fn silent_other_engine() {
    let second = FakeEngine::start().await;
    let bench = far_and_db("m-silent", &second).await;
    has(&bench.engine, HERE, 8192);
    let far = bench.store.service("far").unwrap();
    let on = far.read::<On>(Record::On).unwrap().unwrap();
    far.write(Record::On, &On { boot_id: HERE.into(), ..on.clone() }).unwrap();
    let sum = async |verified: bool| {
        for (memory, fits) in [(256, true), (255, false)] {
            total(&bench.engine, memory);
            let judged = asked(&bench, "db").await.unwrap();
            assert_eq!(judged.is_ok(), fits, "{memory}");
            if let Err(refusal) = judged {
                assert_eq!(refusal["runningProfiles"], json!([row("far", 128, verified)]));
            }
        }
        total(&bench.engine, 4096);
        // far uses 28 MiB, which only its engine can tell.
        let promised = if verified { 100 } else { 128 };
        for (available, fits) in [(promised + 128, true), (promised + 127, false)] {
            has(&bench.engine, HERE, available);
            assert_eq!(asked(&bench, "db").await.unwrap().is_ok(), fits, "{available}");
        }
        has(&bench.engine, HERE, 8192);
    };
    sum(true).await;

    // It takes the question and gives no answer: this start waits for it, and
    // holds the lock, for a moment only.
    for request in ["GET /version", "GET /containers/json"] {
        second.fail(request, 1, When::Before, How::Hold);
        let begun = Instant::now();
        total(&bench.engine, 255);
        let refusal = asked(&bench, "db").await.unwrap().unwrap_err();
        assert_eq!(refusal["runningProfiles"], json!([row("far", 128, false)]), "{request}");
        assert!(begun.elapsed() < Duration::from_secs(20), "{request}: {:?}", begun.elapsed());
        second.release();
    }

    // A question would start it, so it gets none, and what is recorded counts.
    let place = far.holdings().unwrap().unwrap().place;
    let asked_before = second.requests().len();
    total(&bench.engine, 255);
    let engines = Engines { waiting: vec![place], ..bench.context("db").engines };
    let db = bench.store.service("db").unwrap();
    let site = wake::site(&bench.context("db")).await.unwrap();
    let (spec, limits) = (db.spec().unwrap().unwrap(), recorded(db).unwrap().limits);
    let refusal = look(&engines, db, &site, &spec, &limits).await.unwrap().unwrap_err();
    assert_eq!(refusal["runningProfiles"], json!([row("far", 128, false)]));
    assert_eq!(second.requests().len(), asked_before);

    // Another engine answers there, which knows nothing of far.
    let id = far.holdings().unwrap().unwrap().engine_id;
    second.info("ID", "another".into());
    sum(false).await;
    second.info("ID", id.into());

    second.off(false);
    sum(false).await;
    // From before this computer started again.
    far.write(Record::On, &On { host_boot: "an earlier boot".into(), boot_id: HERE.into(), ..on.clone() }).unwrap();
    total(&bench.engine, 128);
    assert!(asked(&bench, "db").await.unwrap().is_ok());
    // Nothing is on there.
    far.remove(Record::On).unwrap();
    assert!(asked(&bench, "db").await.unwrap().is_ok());

    // Whether far is on is in no record, and its engine cannot be asked.
    std::fs::write(far.dir().join("service-on.json"), "{").unwrap();
    let unknown = async || {
        let failure = asked(&bench, "db").await.unwrap_err();
        assert!(failure.message.contains("vm stop --profile far"), "{}", failure.message);
    };
    unknown().await;
    second.on();
    unknown().await;

    // Its wake was killed before the start: only the record says that it is on.
    bench.docker("far").await.stop(&container(&bench, "far"), Duration::ZERO).await.unwrap();
    far.write(Record::On, &on).unwrap();
    assert!(asked(&bench, "db").await.unwrap().is_ok());
}

/// The engine of Docker Desktop for Linux beside that of the computer: each
/// kernel has a memory of its own.
#[tokio::test]
async fn another_kernel_has_its_own_memory() {
    let second = FakeEngine::start().await;
    has(&second, THERE, 8192);
    let bench = far_and_db("m-kernel", &second).await;
    has(&bench.engine, HERE, 128);
    total(&bench.engine, 128);
    assert_eq!(asked(&bench, "db").await.unwrap(), Ok(()));
    // Which kernel it is was not recorded: it may be this one.
    let far = bench.store.service("far").unwrap();
    let on = far.read::<On>(Record::On).unwrap().unwrap();
    far.remove(Record::On).unwrap();
    let Err(refusal) = asked(&bench, "db").await.unwrap() else {
        panic!("far was not counted: {:?} after {:?}", second.snapshot().containers, second.requests())
    };
    assert_eq!(refusal["runningProfiles"], json!([row("far", 128, true)]));
    far.write(Record::On, &on).unwrap();
    // Last: the run of far, which has lost its engine, ends far once it is back.
    second.off(false);
    assert_eq!(asked(&bench, "db").await.unwrap(), Ok(()));
}

/// The engine lists `web`, which then goes to sleep.
#[tokio::test]
async fn one_that_goes_to_sleep_meanwhile_refuses_nobody() {
    let (bench, _web) = Bench::on("m-asleep").await;
    bench.add("db", &bench.app, IDLE).await;
    total(&bench.engine, 128);
    let stats = format!("GET /containers/{}/stats", container(&bench, "web"));
    bench.engine.fail(&stats, 1, When::Before, How::Hold);
    let sleeps = async {
        until("web is measured", async || bench.engine.requests().iter().any(|one| one.starts_with(&stats))).await;
        bench.stop("web").await.unwrap();
        bench.engine.release();
    };
    let (judged, ()) = tokio::join!(asked(&bench, "db"), sleeps);
    assert!(judged.unwrap().is_ok());
}

/// The helper that reads the memory has one name for each service, and a wake
/// removes what it finds there.
#[tokio::test]
async fn a_look_does_not_disturb_a_wake() {
    let bench = Bench::new("m-look").await;
    bench.add("web", &bench.app, IDLE).await;
    let context = bench.context("web");
    let site = wake::site(&context).await.unwrap();
    assert!(!site.kernel.here);
    let (service, spec) = (context.service(), context.service().spec().unwrap().unwrap());
    let limits = recorded(service).unwrap().limits;
    let helper = format!("POST /containers/create?name={}", service.names().name(&Object::ProbeReader));
    let helpers = || bench.engine.requests().iter().filter(|one| one.starts_with(&helper)).count();
    let before = helpers();
    assert!(before > 0, "{:?}", bench.engine.requests());

    let wake = bench.store.try_lock(LockName::Lifecycle("web".into())).unwrap().unwrap();
    let ends = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let meanwhile = helpers();
        drop(wake);
        meanwhile
    };
    let (judged, meanwhile) = tokio::join!(look(&context.engines, service, &site, &spec, &limits), ends);
    assert!(judged.unwrap().is_ok());
    assert_eq!((meanwhile, helpers()), (before, before + 1));
}

/// Whatever the user runs from `docker commit` of a service.
#[tokio::test]
async fn a_copy_without_a_limit_is_named() {
    let (bench, _web) = Bench::on("m-copy").await;
    bench.add("db", &bench.app, IDLE).await;
    let labels = bench.docker("web").await.container(&container(&bench, "web")).await.unwrap().unwrap().labels;
    let body = bollard::models::ContainerCreateBody {
        image: Some(bench.app.clone()),
        labels: Some(labels.into_iter().collect()),
        ..Default::default()
    };
    let (copy, _) = bench.docker("web").await.create("copy", body).await.unwrap();
    bench.docker("web").await.start(&copy).await.unwrap();
    let refusal = asked(&bench, "db").await.unwrap().unwrap_err();
    assert_eq!(refusal["reasons"], json!(["measurementFailed"]));
    assert_eq!(refusal["runningProfiles"], json!([row("web", 128, true), {"name": "web", "memoryMiB": null, "verified": true}]));
    assert!(sentence(&refusal).contains("a container with the labels of web has no memory limit"), "{refusal}");
}

/// Requirement 3.5: a run that systemd starts has no variable of the shell.
#[tokio::test]
async fn recorded_settings() {
    let bench = Bench::new("m-settings").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 10").await;
    total(&bench.engine, 1152);
    let settings = parse(texts(NAMES[0], "1024"), System::Linux).unwrap();
    let context = bench.context("web");
    switch::bring_up(&context, &bench.openers, Purpose::Start, &settings, &CancellationToken::new()).await.unwrap();
    drop(client(web).await.unwrap());
    until("asleep", || bench.is_asleep("web")).await;
    // Enough without the reserve.
    total(&bench.engine, 1151);
    assert!(client(web).await.is_err());
    let refusal = bench.outcome("web").unwrap().refusal.unwrap();
    assert_eq!((&refusal["reasons"], &refusal["limits"]["memoryReserveMiB"]), (&json!(["memory"]), &json!(1024)));

    // The next `vm start` has none.
    let settings = parse(BTreeMap::new(), System::Linux).unwrap();
    switch::bring_up(&context, &bench.openers, Purpose::Start, &settings, &CancellationToken::new()).await.unwrap();
    assert_eq!(bench.outcome("web").unwrap().result, "ready");
}

/// A wake without a limit that the user has set is not what was asked for.
#[tokio::test]
async fn a_recorded_limit_that_is_not_understood_ends_the_wake() {
    let bench = Bench::new("m-damaged").await;
    bench.add("web", &bench.app, IDLE).await;
    let service = bench.store.service("web").unwrap();
    let damaged =
        [(NAMES[0], "102\0"), ("HAMN_ADMISSION_MEMORY_RESERVE", "1024"), (NAMES[0], "much"), (NAMES[1], "warn")];
    for (name, text) in damaged {
        service.write(Record::Admission, &texts(name, text)).unwrap();
        let failure = recorded(service).err().unwrap();
        assert_eq!(failure.code, "recordInvalid", "{name}={text:?}");
        assert!(failure.message.contains("vm start --profile web"), "{}", failure.message);
        assert_eq!(asked(&bench, "web").await.unwrap_err().code, "recordInvalid");
    }
}

#[tokio::test]
async fn an_outlook_changes_nothing() {
    let second = FakeEngine::start().await;
    let bench = Bench::beside("m-outlook", &second).await;
    let boot = clock::boot().unwrap();
    let is_linux = cfg!(target_os = "linux");
    // On macOS no engine has the kernel of the computer, and nobody is judged.
    if is_linux {
        has(&bench.engine, &boot, 1);
        has(&second, &boot, 1);
    }
    for name in ["db", "web", "other"] {
        bench.add(name, &bench.app, IDLE).await;
    }
    bench.add_beside("far", &bench.app, IDLE).await;
    let reserved = bench.store.service("other").unwrap();
    reserved.write(Record::Admission, &texts(NAMES[0], "1024")).unwrap();
    bench.start("web").await.unwrap();
    total(&bench.engine, 256);

    let names: Vec<String> = ["db", "far", "other", "nobody", "../x"].map(String::from).into();
    let engines = bench.context("db").engines;
    let (before, containers) = (files(&bench), bench.engine.snapshot().containers);
    let asked = bench.engine.requests().len();
    let starts = bench.store.try_lock(LockName::Admission).unwrap().unwrap();
    let Outlook { wakes: seen, running } = outlook(&engines, &bench.store, &names).await;
    // Windows lets nobody read a file that is locked.
    drop(starts);
    assert_eq!((files(&bench), bench.engine.snapshot().containers), (before, containers));
    let requests = bench.engine.requests().split_off(asked);
    assert!(requests.iter().all(|one| one.starts_with("GET ")), "{requests:?}");
    // On Windows a question could start an engine or keep it on, so none is asked.
    let asks = usize::from(!cfg!(windows));
    assert_eq!(requests.iter().filter(|one| one.starts_with("GET /containers/json")).count(), asks, "{requests:?}");
    assert!(asks > 0 || requests.is_empty(), "{requests:?}");
    // Found with the same look, and also where the memory cannot be judged.
    let web = bench.store.service("web").unwrap();
    let runs = web.names().name(&Object::Service(web.spec().unwrap().unwrap().number));
    let nothing = |name: &str| (name.to_owned(), Vec::new());
    assert_eq!(running, BTreeMap::from([nothing("db"), nothing("far"), nothing("other")]));
    let of_web = outlook(&engines, &bench.store, &["web".into()]).await.running.remove("web");
    if cfg!(windows) {
        assert_eq!(of_web, None, "it is on by its record, and nobody was asked what runs");
    } else {
        assert!(of_web.as_ref().is_some_and(|names| names.contains(&runs)), "{runs} is not in {of_web:?}");
    }
    assert_eq!(seen.keys().collect::<Vec<_>>(), ["db", "far", "other"]);
    if !is_linux {
        assert!(seen.values().all(|told| told.as_ref().is_err_and(|why| why.contains("another kernel"))), "{seen:?}");
        return;
    }
    let is_admitted = |name: &str| matches!(seen[name], Ok(Ok(_)));
    assert!(is_admitted("db") && is_admitted("far"), "{seen:?}");
    let refusal = seen["other"].as_ref().unwrap().as_ref().unwrap_err();
    assert_eq!((&refusal["reasons"], &refusal["runningProfiles"]), (&json!(["memory"]), &json!([row("web", 128, true)])));

    // As on macOS the numbers are there also when nothing speaks against a wake.
    let rows = crate::service::view::list(&bench.store, &engines, &bench.openers).await.unwrap();
    let wake = rows.as_array().unwrap().iter().find(|row| row["name"] == "db").unwrap()["wake"].clone();
    assert_eq!(wake, json!({"admitted": true, "reasons": [], "runningMemoryMiB": 128, "totalMemoryMiB": 256}));

    // One that does not answer costs only its own services.
    second.fail("GET /version", 1, When::Before, How::Hold);
    let judged = async || {
        let seen = outlook(&engines, &bench.store, &names).await.wakes;
        assert!(seen.values().filter_map(|told| told.as_ref().err()).all(|why| why.contains("did not answer")), "{seen:?}");
        seen.into_iter().filter(|(_, told)| told.is_ok()).map(|(name, _)| name).collect::<Vec<_>>()
    };
    assert_eq!(judged().await, ["db", "other"]);
    second.release();
    bench.engine.off(false);
    assert_eq!(judged().await, ["far"]);
}
/// Each file of the home, with what is in it.
fn files(bench: &Bench) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![bench.store.root.clone()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            match std::fs::read(&path) {
                _ if path.is_dir() => folders.push(path),
                Ok(bytes) => drop(found.insert(path, bytes)),
                // Sockets.
                Err(_) => {}
            }
        }
    }
    found
}

fn windows_has(bench: &Bench, mib: u64) {
    *bench.engines.windows.instead.as_ref().unwrap().available_bytes.lock().unwrap() = Some(mib << 20);
}

/// Requirement 15.12: both have passed the first look at the same memory.
#[tokio::test]
async fn two_services_are_not_promised_the_same_memory_of_windows() {
    let (bench, _wsl) = Bench::in_wsl("m-wsl-two").await;
    uses(&bench.engine, 28);
    for name in ["web", "db"] {
        bench.add(name, &bench.app, IDLE).await;
    }
    bench.start("web").await.unwrap();
    // web may still take 100 MiB.
    for (mib, fits) in [(228, true), (227, false)] {
        windows_has(&bench, mib);
        let db = bench.store.service("db").unwrap();
        let spec = db.spec().unwrap().unwrap();
        assert_eq!(first_look(&bench.engines.windows, db, &spec, Some(0)).unwrap(), Ok(()));
        let judged = asked(&bench, "db").await.unwrap();
        assert_eq!(judged.is_ok(), fits, "{mib}");
        if let Err(refusal) = judged {
            assert_eq!(refusal["reasons"], json!(["memoryPressure"]));
            assert_eq!(refusal["runningProfiles"], json!([row("web", 128, true)]));
        }
    }
    bench.stop("web").await.unwrap();
}

/// The machine asks for no judgement while it lets time pass after a failure.
#[tokio::test]
async fn a_refusal_of_windows_is_for_one_attempt() {
    let (bench, _wsl) = Bench::in_wsl("m-wsl-again").await;
    let address = bench.add("web", &bench.app, IDLE).await;
    let last_failure_ms = Some(crate::service::clock::wall_ms());
    let last = Outcome { schema_version: 1, failures: 2, last_failure_ms, ..Outcome::default() };
    bench.store.service("web").unwrap().write(Record::Outcome, &last).unwrap();
    windows_has(&bench, 100);
    bench.open("web").await;
    assert!(client(address).await.is_err());
    assert_ne!(bench.outcome("web").unwrap().result, "refused", "it came too late for this");
    windows_has(&bench, 4096);
    until("it answers", async || {
        let answers = client(address).await.is_ok();
        assert_ne!(bench.outcome("web").unwrap().result, "refused");
        answers
    })
    .await;
    bench.stop("web").await.unwrap();
}

/// What a replacement ends gives its memory back; what cannot be read refuses.
#[tokio::test]
async fn a_first_look_counts_what_a_replacement_frees() {
    let (bench, _wsl) = Bench::in_wsl("m-wsl-first").await;
    bench.register("web", &bench.app, IDLE).await;
    let web = bench.store.service("web").unwrap();
    let spec = web.spec().unwrap().unwrap();
    windows_has(&bench, 100);
    let look = |used| first_look(&bench.engines.windows, web, &spec, used).unwrap();
    assert!(look(Some(28 << 20)).is_ok());
    let refusal = look(Some((28 << 20) - 1)).unwrap_err();
    assert_eq!((&refusal["measured"]["memoryPressure"], &refusal["request"]["memoryMiB"]), (&json!("critical"), &json!(128)));
    assert_eq!(look(None).unwrap_err()["reasons"], json!(["measurementFailed"]));
    let linux = Store { root: bench.store.root.clone(), home: bench.store.home.clone(), system: System::Linux };
    let web = linux.service("web").unwrap();
    assert!(first_look(&Windows::default(), web, &spec, None).unwrap().is_ok(), "Linux has no such look");
}

/// Design 17.7: all distributions have one kernel, and whatever ran under
/// another one ended when WSL did. The record of it can still be there while its
/// engine does not answer.
#[tokio::test]
async fn a_service_from_before_wsl_was_started_again_counts_no_more() {
    let (mut bench, wsl) = Bench::in_wsl("m-wsl-kernel").await;
    has(&bench.engine, HERE, 8192);
    for name in ["web", "far"] {
        bench.add(name, &bench.app, IDLE).await;
    }
    asked(&bench, "web").await.unwrap().unwrap();
    let place = Place::Wsl { distribution: "Debian".into(), socket: "/var/run/docker.sock".into() };
    bench.engines.besides.push((place.clone(), ([127, 0, 0, 1], 9).into()));
    wsl.turn("Debian", true);
    let far = bench.store.service("far").unwrap();
    far.update_holdings(|holdings| (holdings.place, holdings.engine_id) = (place.clone(), "debian".into())).unwrap();
    total(&bench.engine, 255);
    for (boot_id, fits) in [(HERE, false), (THERE, true)] {
        let on = On {
            schema_version: 1,
            place: place.clone(),
            engine_id: "debian".into(),
            memory_mib: 128,
            boot_id: boot_id.into(),
            host_boot: boot().unwrap(),
        };
        far.write(Record::On, &on).unwrap();
        assert_eq!(asked(&bench, "web").await.unwrap().is_ok(), fits, "{boot_id}");
    }
}

/// An imported copy has the ID of the first distribution and runs beside it.
#[tokio::test]
async fn a_copy_of_a_distribution_is_an_engine_of_its_own() {
    let copy = FakeEngine::start().await;
    let second = Place::Wsl { distribution: "Copy".into(), socket: "/var/run/docker.sock".into() };
    let (mut bench, wsl) = Bench::in_wsl_beside("m-wsl-copy", vec![(second.clone(), copy.address())]).await;
    for engine in [&bench.engine, &copy] {
        has(engine, HERE, 8192);
        engine.info("ID", "both".into());
    }
    let app = copy.image("app", crate::service::fake_engine::Image::default());
    let first = bench.place.clone();
    wsl.turn("Copy", true);
    for name in ["web", "db"] {
        bench.add(name, &bench.app, IDLE).await;
    }
    bench.place = Some(second);
    bench.add("far", &app, IDLE).await;
    bench.place = first;
    for name in ["web", "far"] {
        bench.start(name).await.unwrap();
    }
    for is_answering in [true, false] {
        if !is_answering {
            copy.off(false);
        }
        for (mib, fits) in [(384, true), (383, false)] {
            total(&bench.engine, mib);
            let judged = asked(&bench, "db").await.unwrap();
            assert_eq!(judged.is_ok(), fits, "{mib} {is_answering}");
            if let Err(refusal) = judged {
                assert_eq!(refusal["runningProfiles"], json!([row("far", 128, is_answering), row("web", 128, true)]));
            }
        }
    }
}
/// The copy has the containers of the first as well, with their IDs.
#[tokio::test]
async fn the_same_container_runs_in_a_distribution_and_in_its_copy() {
    let (mut bench, wsl) = Bench::in_wsl("m-wsl-ids").await;
    has(&bench.engine, HERE, 8192);
    let second = Place::Wsl { distribution: "Copy".into(), socket: "/var/run/docker.sock".into() };
    bench.engines.besides.push((second.clone(), bench.engine.address()));
    wsl.turn("Copy", true);
    for name in ["web", "db", "far"] {
        bench.add(name, &bench.app, IDLE).await;
    }
    bench.start("web").await.unwrap();
    // One that is off there, so that the copy is known.
    bench.store.service("far").unwrap().update_holdings(|holdings| holdings.place = second).unwrap();
    for (mib, fits) in [(384, true), (383, false)] {
        total(&bench.engine, mib);
        assert_eq!(asked(&bench, "db").await.unwrap().is_ok(), fits, "{mib}");
    }
}

/// Requirement 15.8: `vm list` and `vm status` ask no distribution.
#[tokio::test]
async fn an_outlook_on_windows_asks_nobody() {
    let (bench, wsl) = Bench::in_wsl("m-asks").await;
    bench.add("web", &bench.app, IDLE).await;
    let (requests, asked) = (bench.engine.requests().len(), wsl.asked.lock().unwrap().len());
    let told = outlook(&bench.engines, &bench.store, &["web".into()]).await;
    let Err(why) = &told.wakes["web"] else { panic!("nobody can judge it") };
    assert!(why.contains("whose memory only a container there can read"), "{why}");
    assert!(told.running["web"].is_empty(), "no on-record: nothing runs");
    assert_eq!((bench.engine.requests().len(), wsl.asked.lock().unwrap().len()), (requests, asked));
}
