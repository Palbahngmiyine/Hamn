use super::{
    bench::{Bench, client, until},
    *,
};
use crate::service::{
    fake_engine::{How, When},
    store::TestHome,
};
use futures_util::StreamExt;

#[tokio::test]
async fn helper_is_loaded_again() {
    let (bench, web) = Bench::on("w-pruned").await;
    bench.stop("web").await.unwrap();
    let there = bench.engine.snapshot().tags;
    let helper = there.iter().find(|tag| tag.starts_with("hamn-helper/")).unwrap();
    bench.docker("web").await.untag(helper).await.unwrap();
    bench.open("web").await;
    client(web).await.unwrap();
    assert_eq!(bench.engine.snapshot().tags, there);
}

/// The engine removes an image with its last name.
#[tokio::test]
async fn a_helper_tag_that_somebody_gave_to_another_image_stays() {
    let bench = Bench::new("w-taken").await;
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    let engine = bench.docker("web").await;
    let tag = bench.engine.snapshot().tags.into_iter().find(|tag| tag.starts_with("hamn-helper/")).unwrap();
    let ours = engine.image(&tag).await.unwrap().unwrap().id;
    let theirs = bench.engine.image("theirs", Default::default());
    engine.tag(&theirs, &tag).await.unwrap();
    engine.untag("theirs:latest").await.unwrap();
    bench.store.service("web").unwrap().set_deleted(true).unwrap();
    forget_helper(&bench.context("web"), &engine).await;
    assert_eq!(engine.image(&tag).await.unwrap().map(|image| image.id), Some(theirs));

    engine.tag(&ours, &tag).await.unwrap();
    forget_helper(&bench.context("web"), &engine).await;
    assert!(engine.image(&tag).await.unwrap().is_none());
}

/// It is replaced and put back while somebody looks.
#[test]
fn a_definition_and_its_settings_are_of_one_version() {
    use std::{sync::atomic::{AtomicBool, Ordering}, time::Instant};
    let home = TestHome::new("w-one");
    let texts = [TestHome::CONFIG.to_owned(), TestHome::CONFIG.replace("cpus: 1\n", "cpus: 2\n")];
    home.add("web", &texts[0]);
    let service = home.store.service("web").unwrap();
    let (config, next) = (service.dir().join("config.yaml"), service.dir().join("next"));
    let is_over = AtomicBool::new(false);
    let is_mixed = std::thread::scope(|scope| {
        scope.spawn(|| {
            for text in texts.iter().cycle().take_while(|_| !is_over.load(Ordering::Relaxed)) {
                std::fs::copy(&config, &next).and_then(|_| std::fs::write(&next, text)).unwrap();
                std::fs::rename(&next, &config).unwrap();
            }
        });
        let begun = Instant::now();
        let mut is_mixed = false;
        while !is_mixed && begun.elapsed() < Duration::from_secs(2) {
            // A look that fails is not of this test, and must not leave the thread.
            if let Ok(Some((definition, spec))) = stored(service) {
                is_mixed = spec::spec(&definition).unwrap().wanted.cpus != spec.wanted.cpus;
            }
        }
        is_over.store(true, Ordering::Relaxed);
        is_mixed
    });
    assert!(!is_mixed);
}

#[tokio::test]
async fn other_engine_confirms_nothing() {
    let (bench, web) = Bench::on("w-other").await;
    bench.engine.info("ID", "another".into());
    let failure = bench.stop("web").await.unwrap_err();
    assert_eq!(failure.code, "conflict");
    assert!(failure.message.contains("its address is closed"), "{}", failure.message);
    assert!(client(web).await.is_err() && bench.report("web").await.is_none());
    assert!(bench.promised("web"));
    assert_eq!(bench.store.service("web").unwrap().operation().status, "failed");
}

/// Its run was killed: the container went on with nobody to read its output.
/// Whoever stops it says so in the log, once: the next wake, `vm stop`, or
/// ExecStopPost, after which the next wake finds nothing.
#[tokio::test]
async fn gap_is_noted() {
    let bench = Bench::new("w-gap").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let service = bench.store.service("web").unwrap();
    let container = service.holdings().unwrap().unwrap().containers["7"].id.clone();
    let run_alone = async || bench.docker("web").await.start(&container).await.unwrap();
    let notes = || {
        let (lines, _) = output::tail(&service.dir().join("logs"), 50, &[]).unwrap();
        lines.iter().filter(|line| line.contains("output was not received")).count()
    };
    run_alone().await;
    clean(&bench.context("web"), GRACE, Duration::from_secs(20), Probes::Leave).await.unwrap();
    assert_eq!((notes(), bench.busy()), (1, Vec::new()));

    bench.open("web").await;
    drop(client(web).await.unwrap());
    assert_eq!(notes(), 1);
    // A run that ends the service itself has read everything.
    bench.stop("web").await.unwrap();
    assert_eq!(notes(), 1);

    run_alone().await;
    bench.stop("web").await.unwrap();
    assert_eq!(notes(), 2);
    run_alone().await;
    bench.open("web").await;
    client(web).await.unwrap();
    assert_eq!(notes(), 3);
}

/// The engine makes a helper that nobody waits for any more, and until then it
/// says that there is none.
#[tokio::test]
async fn a_helper_that_is_being_made_does_not_stay() {
    let bench = Bench::new("w-making").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let before = bench.engine.snapshot().containers;
    let helper = bench.store.service("web").unwrap().names().name(&Object::InnerHelper);
    // The probes of a wake are made before it.
    let request = format!("POST /containers/create?name={helper}&");
    bench.engine.fail(&request, 1, When::Before, How::Slow(Duration::from_millis(800)));
    bench.open("web").await;
    let waiting = tokio::spawn(client(web));
    until("the helper is asked for", async || bench.engine.requests().iter().any(|one| one.starts_with(&request))).await;
    bench.stop("web").await.unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(bench.engine.snapshot().containers.keys().eq(before.keys()), "{:?}", bench.engine.snapshot().containers);
    assert!(waiting.await.unwrap().is_err());
}

/// The same for each probe of a wake: `vm stop` has the lock only when the
/// engine is done with it.
#[tokio::test]
async fn a_probe_that_is_being_made_does_not_stay() {
    for object in [Object::ProbeReader, Object::ProbeReceiver, Object::ProbeSender] {
        let bench = Bench::new(&format!("w-{}", object.role())).await;
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        let probe = bench.store.service("web").unwrap().names().name(&object);
        let request = format!("POST /containers/create?name={probe}&");
        let asked = async || bench.engine.requests().iter().filter(|one| one.starts_with(&request)).count();
        let before = asked().await;
        bench.engine.fail(&request, 1, When::Before, How::Slow(Duration::from_millis(800)));
        bench.open("web").await;
        let waiting = tokio::spawn(client(web));
        until("the probe is asked for", async || asked().await > before).await;
        bench.stop("web").await.unwrap();
        // The process of the run ends with it, so nothing may be left to do.
        let requests = bench.engine.requests();
        assert_eq!(bench.busy(), Vec::<String>::new());
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(bench.engine.requests()[requests.len()..], [""; 0]);
        assert_eq!(bench.busy(), Vec::<String>::new());
        assert!(waiting.await.unwrap().is_err() && bench.container("web").1.is_empty());
    }
}

/// An engine that does not come to an end with it holds nobody up for longer
/// than systemd waits.
#[tokio::test]
async fn a_probe_that_takes_too_long_is_not_waited_for() {
    let bench = Bench::new("w-too-long").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let request = format!(
        "POST /containers/create?name={}&",
        bench.store.service("web").unwrap().names().name(&Object::ProbeReceiver)
    );
    bench.engine.fail(&request, 1, When::Before, How::Slow(Duration::from_secs(60)));
    bench.open("web").await;
    let waiting = tokio::spawn(client(web));
    until("the probe is asked for", async || {
        bench.engine.requests().iter().any(|one| one.starts_with(&request))
    })
    .await;
    tokio::time::timeout(Duration::from_secs(28), bench.stop("web")).await.expect("in time").unwrap();
    assert!(waiting.await.unwrap().is_err() && bench.container("web").1.is_empty());
}

/// The same for the start of the service: until the engine has done it, there is
/// nothing that it could stop. A stop gives the clients and the output 5 s first.
#[tokio::test]
async fn a_service_that_is_being_started_does_not_stay_on() {
    let bench = Bench::new("w-starting").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let id = bench.store.service("web").unwrap().holdings().unwrap().unwrap().containers["7"].id.clone();
    let request = format!("POST /containers/{id}/start");
    bench.engine.fail(&request, 1, When::Before, How::Slow(Duration::from_secs(8)));
    bench.open("web").await;
    let waiting = tokio::spawn(client(web));
    until("the start is asked for", async || bench.engine.requests().iter().any(|one| one.starts_with(&request))).await;
    let done = tokio::time::Instant::now() + Duration::from_secs(9);
    bench.stop("web").await.unwrap();
    assert!(!bench.promised("web"));
    tokio::time::sleep_until(done).await;
    assert_eq!(bench.busy(), Vec::<String>::new());
    assert!(waiting.await.unwrap().is_err());
}

/// Each run waits for the end of its service. An engine that does not give that
/// answer would keep something of every one.
#[tokio::test]
async fn a_wait_that_the_engine_never_answers_ends_with_its_run() {
    let bench = Bench::new("w-waits").await;
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    let id = bench.store.service("web").unwrap().holdings().unwrap().unwrap().containers["7"].id.clone();
    let run = async |holds| {
        if holds {
            bench.engine.fail(&format!("POST /containers/{id}/wait"), 1, When::After, How::Hold);
        }
        bench.start("web").await.unwrap();
        bench.stop("web").await.unwrap();
    };
    let tasks = || tokio::runtime::Handle::current().metrics().num_alive_tasks();
    run(false).await;
    // A few are those of connections that the client keeps for the next request.
    let most = tasks() + 4;
    for _ in 0..5 {
        run(true).await;
    }
    until("nothing waits", async || tasks() <= most).await;
}

/// `service-clean` without the lock: a registration may run a probe right now.
#[tokio::test]
async fn clean_leaves_probes() {
    let bench = Bench::new("w-probes").await;
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    let context = bench.context("web");
    let service = context.service();
    let engine = bench.docker("web").await;
    let probes = [Object::ProbeReader, Object::ProbeReceiver, Object::ProbeSender];
    for probe in &probes {
        let body = ContainerCreateBody {
            image: Some(bench.engine.helper()),
            cmd: Some(vec!["receive".into(), "9000".into()]),
            labels: Some(objects::labels(service, probe)),
            ..Default::default()
        };
        engine.create(&service.names().name(probe), body).await.unwrap();
    }
    clean(&context, GRACE, Duration::from_secs(5), Probes::Leave).await.unwrap();
    assert_eq!(bench.busy().len(), probes.len());
    clean(&context, GRACE, Duration::from_secs(5), Probes::Remove).await.unwrap();
    assert_eq!(bench.busy(), Vec::<String>::new());
}

#[tokio::test]
async fn clean_gives_up() {
    let (bench, _web) = Bench::on("w-gives-up").await;
    bench.engine.fail("GET /containers/json", 1, When::Before, How::Hold);
    let begun = std::time::Instant::now();
    let failure = clean(&bench.context("web"), GRACE, Duration::from_secs(1), Probes::Leave).await.err().unwrap();
    assert_eq!(failure.code, "outcomeUnknown");
    assert!(begun.elapsed() < Duration::from_secs(5) && bench.promised("web"));
}

/// Each request of a wake fails in turn, before and after its effect. Then
/// `vm stop` leaves nothing that runs, and the service answers afterwards.
#[tokio::test(flavor = "multi_thread")]
async fn every_request_may_fail() {
    // A new network is the longest wake: isolation is tried again.
    let forget = |bench: &Bench| {
        bench.store.service("web").unwrap().update_holdings(|holdings| holdings.isolation = None).unwrap();
    };
    let (bench, _web) = Bench::on("w-count").await;
    bench.stop("web").await.unwrap();
    forget(&bench);
    let before = bench.engine.requests().len();
    bench.start("web").await.unwrap();
    let requests = bench.engine.requests().len() - before;
    assert!(requests > 5);
    let ways = [(When::Before, How::Drop), (When::After, How::Drop), (When::Before, How::Status(500, "no"))];
    let cases =
        (1..=requests).flat_map(|nth| ways.clone().into_iter().enumerate().map(move |(way, (when, how))| (nth, way, when, how)));
    let cases = cases.collect::<Vec<_>>();
    futures_util::stream::iter(cases)
        .map(|(nth, way, when, how)| tokio::spawn(async move {
            let shown = format!("request {nth}, {when:?} {how:?}");
            let (bench, web) = Bench::on(&format!("w-{nth}-{way}")).await;
            bench.stop("web").await.unwrap();
            forget(&bench);
            let networks = bench.engine.snapshot().networks;
            bench.engine.fail("", nth, when, how);
            // It may succeed: some answers are asked for again.
            let _ = bench.start("web").await;
            bench.stop("web").await.unwrap_or_else(|failure| panic!("{shown}: {failure:?}"));
            assert_eq!((bench.busy(), bench.promised("web")), (Vec::new(), false), "{shown}");
            assert_eq!(bench.engine.snapshot().networks, networks, "{shown}");
            assert!(!bench.container("web").1.is_empty(), "{shown}: the root disk is another one");
            bench.start("web").await.unwrap_or_else(|failure| panic!("{shown}: {failure:?}"));
            client(web).await.unwrap();
        }))
        .buffer_unordered(16)
        .for_each(async |case| case.unwrap())
        .await;
}

/// The program takes what a service gives it and nothing else (13.12).
#[test]
fn a_helper_can_do_nothing_else() {
    let home = TestHome::new("w-body");
    let config = TestHome::CONFIG;
    home.add("db", &config.replace("port: 80", "port: 5432").replace(":18080", ":18081"));
    home.add("web", &config.replace("cpus: 1", "cpus: 1\nconnects: [db]"));
    let service = home.store.service("web").unwrap();
    let body = |object| {
        let spec = service.spec().unwrap().unwrap();
        helper_command(service, &spec, "c0ffee", &object).unwrap()
    };
    let (command, network, addresses) = body(Object::InnerHelper);
    assert_eq!((command.join(" ").as_str(), network.as_str()), ("inner 80", "container:c0ffee"));
    assert!(addresses.is_empty());
    let (command, network, addresses) = body(Object::OuterHelper);
    assert_eq!(command, ["outer", &format!("{}:5432=db", addresses[0])]);
    assert_eq!(network, service.names().name(&Object::Network));
    let body = helper_body(service, "sha256:1", &Object::OuterHelper, (command, network, addresses));
    let host = body.host_config.unwrap();
    assert_eq!(host.cap_drop.unwrap(), ["ALL"]);
    assert_eq!(host.security_opt.unwrap(), ["no-new-privileges"]);
    assert_eq!((host.readonly_rootfs, host.auto_remove, host.pids_limit), (Some(true), Some(true), Some(16)));
    assert!(body.exposed_ports.is_none() && host.port_bindings.is_none() && host.binds.is_none());
}

#[test]
fn random_bytes_differ() {
    assert_ne!(random::<16>().unwrap(), random::<16>().unwrap());
}

const UBUNTU: &str = "Ubuntu";

/// Requirement 15.8 and design 17.6: a connection starts the distribution, and
/// waits for the engine that comes up in it.
#[tokio::test]
async fn a_connection_starts_the_distribution_and_waits_for_its_engine() {
    let (bench, installed) = Bench::in_wsl("w-cold").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.open("web").await;
    bench.engine.off(true);
    installed.turn(UBUNTU, false);
    let waiting = tokio::spawn(client(web));
    // What a request for the engine does there, though nothing listens yet.
    until("it waits for the engine", async || bench.report("web").await.is_some_and(|run| run.state == "starting")).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(!waiting.is_finished() && bench.outcome("web").is_none());
    installed.turn(UBUNTU, true);
    bench.engine.on();
    waiting.await.unwrap().unwrap();
    bench.stop("web").await.unwrap();
    assert_eq!((bench.busy(), bench.promised("web")), (Vec::new(), false));
}

/// Requirement 15.11: whoever turned the distribution off ended the container
/// with it, and no end of a run and no command turns it on again.
#[tokio::test]
async fn a_distribution_that_was_turned_off_is_not_started_to_stop_a_service() {
    let (bench, installed) = Bench::in_wsl("w-term").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.start("web").await.unwrap();
    assert!(bench.promised("web"));
    installed.turn(UBUNTU, false);
    let before = bench.engine.requests().len();
    bench.stop("web").await.unwrap();
    assert_eq!(bench.engine.requests()[before..], [""; 0]);
    assert!(!bench.promised("web") && client(web).await.is_err());
    bench.stop("web").await.unwrap();
    assert_eq!(bench.engine.requests().len(), before);
}

/// The record that it is on stays while nobody knows.
#[tokio::test]
async fn a_service_is_not_called_stopped_when_wsl_does_not_answer() {
    let (bench, installed) = Bench::in_wsl("w-unknown").await;
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.start("web").await.unwrap();
    installed.fails(true);
    let failure = bench.stop("web").await.unwrap_err();
    assert_eq!(failure.code, "platformUnavailable", "{}", failure.message);
    assert!(failure.message.contains("its address is closed") && bench.promised("web"), "{}", failure.message);
    installed.fails(false);
    bench.stop("web").await.unwrap();
    assert!(!bench.promised("web") && bench.busy().is_empty());
}

/// Requirement 15.12.
#[tokio::test]
async fn too_little_memory_of_windows_starts_no_distribution() {
    let (bench, installed) = Bench::in_wsl("w-look").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let available = |bytes| *bench.engines.windows.instead.as_ref().unwrap().available_bytes.lock().unwrap() = bytes;
    for (bytes, reason, words) in [
        (Some((128 << 20) - 1), "memoryPressure", "Windows has less than the 128 MiB"),
        (None, "measurementFailed", "cannot be measured"),
    ] {
        installed.turn(UBUNTU, false);
        let before = bench.engine.requests().len();
        available(bytes);
        let failure = bench.start("web").await.err().unwrap();
        assert_eq!(failure.code, "admissionRefused", "{}", failure.message);
        assert!(failure.message.contains(words), "{}", failure.message);
        let details = failure.details.unwrap();
        assert_eq!((&details["reasons"], &details["runningProfiles"]), (&serde_json::json!([reason]), &serde_json::json!([])));
        assert_eq!(bench.engine.requests()[before..], [""; 0]);
        assert!(client(web).await.is_err() && !bench.promised("web"));
    }
    available(Some(128 << 20));
    installed.turn(UBUNTU, true);
    bench.start("web").await.unwrap();
    bench.stop("web").await.unwrap();
}
