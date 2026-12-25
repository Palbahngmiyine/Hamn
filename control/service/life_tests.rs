//! Commands that overlap, end early or find a record gone or damaged, as a user
//! meets them: through `answer`, with the resident process of the bench.
use super::*;
use crate::service::{
    engine::Fault,
    fake_engine::{App, How, Image, When},
    store::TestHome,
    wake::bench::{Bench, client, free_address, until},
};
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicUsize, Ordering},
};

/// The service `web`, by its definition file.
struct Life {
    bench: Bench,
    files: TestHome,
    web: SocketAddr,
    count: AtomicUsize,
}
impl Life {
    /// `running`: registered, started and answered once; else stopped after it.
    async fn new(label: &str, running: bool) -> Self {
        let life = Self {
            bench: Bench::new(label).await,
            files: TestHome::new(&format!("{label}-f")),
            web: free_address(),
            count: AtomicUsize::new(0),
        };
        life.run("replace").await.unwrap();
        drop(client(life.web).await.unwrap());
        if !running {
            life.run("stop").await.unwrap();
        }
        life
    }
    /// `replace` is a `vm apply --start` with another definition each time.
    fn request(&self, operation: &str) -> Request {
        let mut request =
            Request { profile: Some("web".into()), yes: true, timeout: 600, tail: 200, ..Default::default() };
        let words = match operation {
            "purge" => {
                request.purge = true;
                "vm delete"
            }
            "forget" => {
                request.forget = true;
                "vm delete"
            }
            "replace" => {
                let count = self.count.fetch_add(1, Ordering::Relaxed);
                let file = self.files.path.join(format!("web{count}.yaml"));
                let text = format!(
                    "apiVersion: hamn/v1\nkind: Service\nmetadata: {{name: web}}\nspec:\n  image: {{profile: default, reference: app}}\n  \
                     port: 80\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n  listen: \"{}\"\n  protocol: tcp\n  idleSeconds: 60\n  \
                     env: {{A: \"{count}\"}}\n  data: {{mountPoint: /data, sizeGiB: 1}}\n",
                    self.web
                );
                std::fs::write(&file, text).unwrap();
                request.file = Some(file.to_str().unwrap().into());
                request.start = true;
                "vm apply"
            }
            _ => return Request { words: vec!["vm".into(), operation.into()], ..request },
        };
        request.words = words.split(' ').map(str::to_owned).collect();
        request
    }
    async fn ask(&self, request: &Request, cancel: &CancellationToken) -> Result<Value> {
        let engines = &self.bench.context("web").engines;
        // A test thread has 2 MiB of stack, and a build without optimization fills them.
        Box::pin(answer(self.bench.store.clone(), engines, &self.bench.openers, request, cancel, None)).await
    }
    async fn run(&self, operation: &str) -> Result<Value> {
        self.ask(&self.request(operation), &CancellationToken::new()).await
    }
    fn service(&self) -> Service<'_> {
        self.bench.store.service("web").unwrap()
    }
    fn running(&self) -> Vec<String> {
        let all = self.bench.engine.snapshot().containers;
        all.into_iter().filter(|(name, (runs, _))| *runs && name.contains(".service.")).map(|(name, _)| name).collect()
    }
    fn lose_the_engine_record(&self) {
        std::fs::remove_file(self.service().dir().join("service-engine.json")).unwrap();
    }
}

/// Requirement 13.11, also when nobody looked.
#[tokio::test]
async fn a_status_tells_a_container_that_still_runs() {
    let life = Life::new("l-left", true).await;
    life.bench.engine.off(false);
    assert_eq!(life.run("stop").await.unwrap_err().code, "dockerUnreachable");
    let told = async |operation: &str| life.run(operation).await.unwrap().to_string();
    for operation in ["status", "list"] {
        let row = told(operation).await;
        assert!(row.contains("notChecked") || row.contains("not checked"), "{row}");
    }
    assert!(told("status").await.contains("whether something of service web still runs was not checked"));
    life.bench.engine.on();
    let name = life.running().remove(0);
    for operation in ["status", "list"] {
        assert!(told(operation).await.contains(&name), "vm {operation} does not tell that {name} runs");
    }
    assert!(told("status").await.contains("vm stop --profile web ends it"));
    life.run("stop").await.unwrap();
    for operation in ["status", "list"] {
        let row = told(operation).await;
        assert!(!row.contains(&name) && !row.contains("still runs"), "{row}");
    }
}

/// The first takes the service away for good while the second waits for it.
#[tokio::test]
async fn a_delete_beside_a_purge_finds_nothing_and_leaves_nothing() {
    for (second, told) in [
        ("purge", json!({"deleted": true, "purged": true, "alreadyAbsent": true})),
        ("delete", json!({"deleted": true})),
    ] {
        let life = Life::new(&format!("l-gone-{second}"), false).await;
        life.bench.engine.fail("DELETE /volumes/", 1, When::Before, How::Slow(Duration::from_secs(1)));
        let (first, answer) = tokio::join!(life.run("purge"), async {
            let removes = async || life.bench.engine.requests().iter().any(|text| text.starts_with("DELETE /volumes/"));
            until("the volume goes", removes).await;
            life.run(second).await
        });
        first.unwrap();
        assert_eq!(answer.unwrap(), told, "{second}");
        assert!(!life.service().dir().exists(), "{second}");
    }
}

/// Requirement 12.17: nothing is told as purged that is still there.
#[tokio::test]
async fn a_purge_after_a_forget_tells_what_is_left() {
    let life = Life::new("l-forgot", false).await;
    let volume = life.service().names().name(&Object::Volume);
    let forgotten = life.run("forget").await.unwrap();
    assert_eq!(forgotten["forgotten"], true);
    let there = life.bench.engine.snapshot();
    let engine = life.bench.context("web").engines.engine(&super::super::store::Place::Unix("/docker.sock".into())).unwrap();
    for _ in 0..2 {
        let failure = life.run("purge").await.unwrap_err();
        assert_eq!(failure.code, "conflict", "{}", failure.message);
        for part in there.containers.keys().chain(there.networks.keys()).chain([&volume]) {
            assert!(failure.message.contains(part.as_str()), "{part} is not in: {}", failure.message);
        }
        assert_eq!(life.bench.engine.snapshot(), there);
    }

    life.bench.engine.off(false);
    let answer = life.run("purge").await.unwrap();
    assert_eq!((&answer["purged"], &answer["alreadyAbsent"]), (&json!(false), &json!(true)), "{answer}");
    assert!(answer["warnings"][0].as_str().unwrap().contains(&volume), "{answer}");
    life.bench.engine.on();

    for container in there.containers.keys() {
        engine.remove(container).await.unwrap();
    }
    for network in there.networks.values() {
        engine.remove_network(network).await.unwrap();
    }
    assert_eq!(life.run("purge").await.unwrap_err().code, "conflict");
    engine.remove_volume(&volume).await.unwrap();
    // One of the same name that is not ours is nobody's data here.
    engine.create_volume(&volume, Default::default()).await.unwrap();
    let absent = json!({"deleted": true, "purged": true, "alreadyAbsent": true});
    assert_eq!(life.run("purge").await.unwrap(), absent);
    assert!(!life.service().dir().exists());
    assert!(matches!(engine.volume(&volume).await, Ok::<_, Fault>(Some(_))));
}

/// service-result.json is a report, and the next start writes another one.
/// Without a replacement nothing asks which version has answered.
#[tokio::test]
async fn a_damaged_report_does_not_keep_a_service_off() {
    let life = Life::new("l-result", false).await;
    let damage = |file: &str| std::fs::write(life.service().dir().join(file), "{").unwrap();
    damage("service-result.json");
    life.run("start").await.unwrap();
    client(life.web).await.unwrap();
    damage("service-answered.json");
    life.run("replace").await.unwrap();
    client(life.web).await.unwrap();
    damage("service-answered.json");
    life.run("reset").await.unwrap();
}

/// Requirement 12.20: a question that has no answer has changed nothing.
#[tokio::test]
async fn an_apply_that_wrote_nothing_does_not_say_that_it_may_have() {
    let life = Life::new("l-asked", true).await;
    let (config, there) = (life.service().config().unwrap(), life.bench.engine.snapshot());
    for how in [How::Drop, How::Status(500, "no")] {
        life.bench.engine.fail("GET /", 1, When::Before, how);
        let failure = life.run("replace").await.unwrap_err();
        assert_eq!(failure.code, "operationFailed", "{}", failure.message);
        assert!(failure.message.starts_with("cannot "), "{}", failure.message);
        assert_eq!((life.service().config().unwrap(), life.bench.engine.snapshot()), (config.clone(), there.clone()));
    }
}

/// Requirements 5.1, 5.3, 13.23 and 13.28: the address goes, whatever is left
/// of the records, and only what is confirmed is told as stopped.
#[tokio::test]
async fn without_the_engine_record_an_address_is_closed_and_nothing_is_confirmed() {
    for operation in ["stop", "reset", "delete", "purge", "forget"] {
        let life = Life::new(&format!("l-norec-{operation}"), true).await;
        life.lose_the_engine_record();
        let row = life.run("status").await.unwrap();
        assert_eq!(row["state"], "running", "{row}");
        assert!(row["recordError"].as_str().is_some_and(|text| text.contains("service-engine.json")), "{row}");
        client(life.web).await.unwrap();
        let answer = life.run(operation).await;
        assert!(client(life.web).await.is_err(), "{operation}: its address answers");
        if operation == "forget" {
            assert_eq!(answer.unwrap()["forgotten"], true);
            continue;
        }
        let failure = answer.unwrap_err();
        assert_eq!(failure.code, "recordInvalid", "{operation}: {}", failure.message);
        assert!(failure.message.contains("nothing confirms that its container has ended"), "{}", failure.message);
        assert!(failure.message.contains("vm delete --forget --profile web"), "{}", failure.message);
        assert!(life.service().is_registered().unwrap());
        assert_eq!(life.run("status").await.unwrap()["state"], "stopped");
    }
}

/// Requirement 12.13. What the service prints is its own, and a value that was
/// given to it as a secret can be in it.
#[tokio::test]
async fn the_logs_do_not_show_a_secret() {
    let life = Life::new("l-logs", false).await;
    let text = life.service().config().unwrap().unwrap();
    let text = text.replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]").replace("  rootDisk", "  secrets: {KEY: \"hunter2\"}\n  rootDisk");
    life.service().set_config(&text).unwrap();
    std::fs::create_dir_all(life.service().dir().join("logs")).unwrap();
    std::fs::write(life.service().dir().join("logs/service.log"), "begins\nkey=hunter2;\tok \u{1b}[1m\n").unwrap();
    let told = life.run("logs").await.unwrap();
    assert_eq!(told["lines"], json!(["begins", "key=[redacted];\tok \u{1b}[1m"]));
    // Without its definition nobody can tell what has to be hidden.
    std::fs::write(life.service().dir().join("config.yaml"), "{").unwrap();
    let failure = life.run("logs").await.unwrap_err();
    assert!(!failure.message.contains("hunter2") && failure.message.contains("logs"), "{}", failure.message);
}
