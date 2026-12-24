//! Runs in a fake engine whose service answers with what it is sent.
use super::*;
use crate::service::{
    fake_engine::{App, How, Image, When},
    policy::identity::Object,
    store::Start,
    wake::bench::{Bench, HURRY, client, until},
};
use std::time::Duration;

/// The least that a definition can have.
const SHORT: &str = "idleSeconds: 10";

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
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

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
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

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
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

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
#[tokio::test]
async fn target_is_reached_while_starting() {
    let bench = web_and_db("d-target", 0, 300).await;
    bench.start("web").await.unwrap();
    until("the answer of db", async || bench.container("web").1.iter().any(|line| line.starts_with("db said"))).await;
}

/// The wait for db is longer than what is left of the deadline of web.
#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
#[tokio::test]
async fn target_wait_stops_the_deadline() {
    let bench = web_and_db("d-deadline", 2800, 1600).await;
    bench.start("web").await.unwrap();
}

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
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

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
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

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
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

/// How often a service that never sleeps and always ends is started in 4 s.
async fn starts(label: &str, token: Option<&str>) -> usize {
    let bench = Bench::new(label).await;
    bench.engine.app(App { exits_after: Some((Duration::ZERO, 1)), ready_after: None, ..App::default() });
    bench.add("web", &bench.app, "").await;
    if let Some(token) = token {
        let start = Start { schema_version: 1, token: token.into() };
        bench.store.service("web").unwrap().write(Record::Start, &start).unwrap();
    }
    bench.open("web").await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    bench.container("web").1.len()
}

/// A token means one start without the back-off, not one at every run.
#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
#[tokio::test]
async fn left_token() {
    let (without, with) = tokio::join!(starts("d-none", None), starts("d-left", Some("dead")));
    assert!(without > 0 && with <= without + 1, "{without} starts, and {with} with a token that was left");
}

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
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

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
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

#[ignore = "P5: needs the bodies of probe, address and the client of resident"]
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
