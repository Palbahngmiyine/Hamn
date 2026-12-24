use super::*;
use crate::service::{
    fake_engine::{How, When},
    mesh::Mesh,
    store::TestHome,
    wake::bench::Bench,
};
use std::sync::Arc;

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
    let store = Store { root: home.store.root.clone(), home: home.store.home.clone(), system: home.store.system };
    let store = Arc::new(store);
    let context =
        Context { store: store.clone(), engines: Default::default(), mesh: Mesh::Sockets(store), name: "web".into() };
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

#[ignore = "P5: needs the bodies of engine and probe"]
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

/// Whatever fails, the engine has what it had, and nothing is registered.
#[ignore = "P5: needs the bodies of engine and probe"]
#[tokio::test]
async fn a_failure_leaves_nothing() {
    let run = async |label: &str, nth: usize| {
        let bench = Bench::new(label).await;
        let context = bench.context("web");
        let before = bench.engine.snapshot();
        if nth > 0 {
            bench.engine.fail("", nth, When::After, How::Status(500, "no"));
        }
        let answer = apply(&context, &bench.openers, request(FILE), &CancellationToken::new(), None).await;
        if answer.is_err() {
            let left = bench.engine.snapshot();
            assert!(!context.service().is_registered().unwrap(), "request {nth}");
            assert_eq!((left.containers, left.networks), (before.containers, before.networks), "request {nth}");
        }
        (answer.is_ok(), bench.engine.requests().len())
    };
    let (is_registered, requests) = run("a-count", 0).await;
    assert!(is_registered && requests > 5);
    for nth in 1..=requests {
        run(&format!("a-{nth}"), nth).await;
    }
}
