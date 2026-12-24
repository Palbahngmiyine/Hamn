use super::*;
use crate::service::{
    fake_engine::{How, When},
    mesh::Mesh,
    store::TestHome,
    wake::bench::{Bench, until},
};

const FILE: &str = "\
apiVersion: hamn/v1
kind: Service
metadata: {name: web}
spec:
  image: {profile: default, reference: app}
  port: 80
  listen: 127.0.0.1:18099
  protocol: tcp
  idleSeconds: 60
  cpus: 1
  memoryMiB: 128
  rootGiB: 1
";

fn request(file: &str) -> Request {
    Request {
        definition: file.into(),
        folder: std::env::temp_dir(),
        dry_run: false,
        start: false,
        until: tokio::time::Instant::now() + Duration::from_secs(600),
    }
}

/// None of them asks an engine: there is none.
#[tokio::test]
async fn what_is_not_supported_yet_is_refused_before_anything_is_made() {
    let home = TestHome::new("a-not-yet");
    let store = home.store.clone();
    let context =
        Context { store: store.clone(), engines: Default::default(), mesh: Mesh::Sockets(store), name: "web".into(), making: Default::default() };
    let build = FILE.replace("reference: app", "build: {context: .}");
    let data = format!("{FILE}  data: {{mountPoint: /data, sizeGiB: 1}}\n");
    let mut looks = request(FILE);
    looks.dry_run = true;
    for (request, code) in [
        (request(&build), "unsupportedOperation"),
        (request(&data), "unsupportedOperation"),
        (looks, "unsupportedOperation"),
        (request(&FILE.replace("name: web", "name: db")), "invalidRequest"),
        (request(&FILE.replace("  port: 80\n", "")), "configurationInvalid"),
    ] {
        let shown = String::from_utf8(request.definition.clone()).unwrap();
        let answer = apply(&context, &Openers::default(), request, &CancellationToken::new(), None).await;
        let failure = answer.unwrap_err();
        assert_eq!(failure.code, code, "{}\n{shown}", failure.message);
        assert!(!context.store.root.exists());
    }
}

#[tokio::test]
async fn registers_once() {
    let bench = Bench::new("a-once").await;
    let context = bench.context("web");
    let apply = async || {
        apply(&context, &bench.openers, request(FILE), &CancellationToken::new(), None).await.map(|answer| {
            (answer["action"].as_str().unwrap().to_owned(), answer["version"].as_str().unwrap().to_owned())
        })
    };
    let (action, version) = apply().await.unwrap();
    assert_eq!((action.as_str(), Some(version.clone())), ("create", context.service().version().unwrap()));
    let made = bench.engine.snapshot();
    assert_eq!((made.containers.len(), made.networks.len()), (1, 1));
    assert_eq!(apply().await.unwrap(), ("none".into(), version));
    assert_eq!(bench.engine.snapshot(), made);
}

/// The engine can make what a killed `vm apply` had asked for after the sweep
/// that the next one begins with.
#[tokio::test]
async fn a_container_that_a_killed_apply_asked_for_goes_when_it_comes_late() {
    let bench = Bench::new("a-late").await;
    let context = bench.context("web");
    let service = context.service();
    let of_service = |number: &str| Object::Service(Number::new(number).unwrap());
    let late = service.names().name(&of_service("late"));
    let created = format!("POST /containers/create?name={}", late.strip_suffix("late").unwrap());
    bench.engine.fail(&created, 1, When::Before, How::Hold);
    let cancel = CancellationToken::new();
    let applied = apply(&context, &bench.openers, request(FILE), &cancel, None);
    let comes_late = async {
        until("the sweep is over", async || bench.engine.requests().iter().any(|text| text.starts_with(&created))).await;
        let body = bollard::models::ContainerCreateBody {
            image: Some("app".into()),
            labels: Some(objects::labels(service, &of_service("late"))),
            ..Default::default()
        };
        bench.docker("web").await.create(&late, body).await.unwrap();
        assert!(bench.engine.snapshot().containers.contains_key(&late));
        bench.engine.release();
    };
    let (answer, ()) = tokio::join!(applied, comes_late);
    answer.unwrap();
    let own = service.names().name(&Object::Service(service.spec().unwrap().unwrap().number));
    assert_eq!(bench.engine.snapshot().containers.into_keys().collect::<Vec<_>>(), [own]);
}

/// The old engine is reached and has nothing of the service any more: its
/// definition does not say that the new one has.
#[tokio::test]
async fn a_service_does_not_move_to_another_engine_yet() {
    let bench = Bench::new("a-moves").await;
    let context = bench.context("web");
    let apply = async || {
        let mut request = request(FILE);
        request.start = true;
        apply(&context, &bench.openers, request, &CancellationToken::new(), None).await
    };
    apply().await.unwrap();
    bench.stop("web").await.unwrap();
    let engine = bench.docker("web").await;
    for container in engine.containers(&bench.store.home.label()).await.unwrap() {
        engine.remove(&container.id).await.unwrap();
    }
    let service = context.service();
    service.update_holdings(|holdings| holdings.engine_id = "old".into()).unwrap();
    let info = crate::service::transport::raw(&Reach::Tcp(bench.engine.address()), "/v1.44/info").await.unwrap();
    let mut info: Value = serde_json::from_slice(&info).unwrap();
    info["ID"] = "old".into();
    // The first question is to the engine of now, the second to the old one.
    bench.engine.fail("GET /info", 2, When::Before, How::Answer(info.to_string().into()));
    let failure = apply().await.unwrap_err();
    assert_eq!(failure.code, "unsupportedOperation", "{}", failure.message);
    assert_eq!(service.holdings().unwrap().unwrap().engine_id, "old");
    assert!(bench.engine.snapshot().containers.is_empty());
}

/// Whatever fails, the engine has what it had, and nothing is registered.
#[tokio::test]
async fn a_failure_leaves_nothing() {
    let run = async |label: &str, nth: usize| {
        let bench = Bench::new(label).await;
        let context = bench.context("web");
        let tags = |tags: Vec<String>| tags.into_iter().filter(|tag| !tag.contains("hamn/helper")).collect::<Vec<_>>();
        let before = bench.engine.snapshot();
        if nth > 0 {
            bench.engine.fail("", nth, When::After, How::Status(500, "no"));
        }
        let answer = apply(&context, &bench.openers, request(FILE), &CancellationToken::new(), None).await;
        if answer.is_err() {
            let left = bench.engine.snapshot();
            assert!(!context.service().is_registered().unwrap(), "request {nth}");
            assert_eq!((left.containers, left.networks), (before.containers, before.networks), "request {nth}");
            assert_eq!(tags(left.tags), tags(before.tags), "request {nth}");
        }
        (answer.is_ok(), bench.engine.requests().len())
    };
    let (is_registered, requests) = run("a-count", 0).await;
    assert!(is_registered && requests > 5);
    for nth in 1..=requests {
        run(&format!("a-{nth}"), nth).await;
    }
}
