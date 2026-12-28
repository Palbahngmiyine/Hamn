//! Commands that overlap, end early or find a record gone or damaged, as a user
//! meets them: through `answer`, with the resident process of the bench.
use super::*;
use crate::service::{
    engine::Fault,
    fake_engine::{App, FakeEngine, How, Image, When},
    store::{Place, TestHome},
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

/// Requirement 12.20, also at the end of the time.
#[tokio::test]
async fn a_command_that_ends_early_says_what_became_of_the_service() {
    for operation in ["reset", "start"] {
        for by_user in [true, false] {
            let life = Life::new(&format!("l-{operation}-{by_user}"), operation != "start").await;
            let engine = &life.bench.engine;
            // The end of the container for a reset, and a new one for the start.
            let held = if operation == "start" {
                "POST /containers/create".into()
            } else {
                let container = life.bench.docker("web").await.container(&life.running()[0]).await.unwrap().unwrap();
                let stop = |seconds| format!("POST /containers/{}/stop?t={seconds}", container.id);
                // The run gives this one up and sends the other.
                engine.fail(&stop(10), 1, When::Before, How::Hold);
                stop(0)
            };
            engine.app(App { ready_after: None, ..App::default() });
            engine.fail(&held, 1, When::Before, How::Hold);
            let asked = engine.requests().len();
            let request = Request { timeout: if by_user { 600 } else { 2 }, ..life.request(operation) };
            let cancel = CancellationToken::new();
            let (answer, ()) = tokio::join!(life.ask(&request, &cancel), async {
                let is_held = async || engine.requests()[asked..].iter().any(|text| text.starts_with(&held));
                until("it is held", is_held).await;
                if by_user {
                    cancel.cancel();
                } else {
                    tokio::time::sleep(Duration::from_millis(2500)).await;
                }
                engine.release();
            });
            let failure = answer.unwrap_err();
            assert_eq!(failure.code, if by_user { "cancelled" } else { "timeout" }, "{}", failure.message);
            // The run ends the container, or after it the reset.
            let told: &[&str] = if operation == "start" {
                &["the start of service web"]
            } else {
                &["its address is closed", "the service is stopped, and its container is the same"]
            };
            assert!(told.iter().any(|told| failure.message.contains(told)), "{operation}: {}", failure.message);
            assert_eq!(failure.message.starts_with("not finished within 2 s; "), !by_user, "{}", failure.message);
        }
    }
    // One that waits for a lock has done nothing but close the address.
    let life = Life::new("l-waits", true).await;
    let lock = LockName::Lifecycle("web".into());
    let _held = life.bench.store.lock(lock, Duration::from_secs(20), &CancellationToken::new()).await.unwrap();
    let failure = life.ask(&Request { timeout: 1, ..life.request("stop") }, &CancellationToken::new()).await.unwrap_err();
    assert_eq!(failure.code, "timeout");
    for part in ["service web", "its address is closed", "nothing confirms that its container has ended"] {
        assert!(failure.message.contains(part), "{part:?} is not in: {}", failure.message);
    }
}

/// The first takes the service away for good while the second waits for it.
#[tokio::test]
async fn a_delete_beside_a_purge_finds_nothing_and_leaves_nothing() {
    for (second, told) in [
        // With where it has looked, since a `--forget` leaves no folder either.
        ("purge", json!({"deleted": true, "purged": true, "alreadyAbsent": true, "warnings": 1})),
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
        let mut answer = answer.unwrap();
        if let Some(warnings) = answer.get_mut("warnings") {
            *warnings = warnings.as_array().unwrap().len().into();
        }
        assert_eq!(answer, told, "{second}");
        assert!(!life.service().dir().exists(), "{second}");
    }
}

/// `--forget` is for an engine that does not answer, and what ran goes on in it.
#[tokio::test]
async fn a_purge_after_a_forget_names_the_helpers_first() {
    let life = Life::new("l-forgot-on", true).await;
    life.bench.engine.off(false);
    life.run("forget").await.unwrap();
    life.bench.engine.on();
    let there = life.bench.engine.snapshot().containers;
    assert!(there.keys().any(|name| name.ends_with(".inner")), "{there:?}");
    let failure = life.run("purge").await.unwrap_err();
    let place = |name: &str| failure.message.find(name).unwrap_or_else(|| panic!("{name} is not in: {}", failure.message));
    let (services, helpers): (Vec<_>, Vec<_>) = there.keys().partition(|name| name.contains(".service."));
    assert!(helpers.iter().all(|helper| place(helper) < place(services[0])), "{}", failure.message);
}

/// Requirement 12.17: nothing is told as purged that is still there.
#[tokio::test]
async fn a_purge_after_a_forget_tells_what_is_left() {
    let life = Life::new("l-forgot", false).await;
    let volume = life.service().names().name(&Object::Volume);
    let forgotten = life.run("forget").await.unwrap();
    assert_eq!(forgotten["forgotten"], true);
    let there = life.bench.engine.snapshot();
    let engine = docker(&life);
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
    let tag = there.tags.iter().find(|tag| tag.starts_with("hamn-service/")).unwrap();
    engine.untag(tag).await.unwrap();
    let answer = life.run("purge").await.unwrap();
    assert_eq!((&answer["purged"], &answer["alreadyAbsent"]), (&json!(true), &json!(true)), "{answer}");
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

/// macOS has no code of its own for it.
#[tokio::test]
async fn a_start_that_a_stop_ends_is_told_so() {
    let life = Life::new("l-code", false).await;
    life.bench.engine.app(App { ready_after: None, ..App::default() });
    let (started, stopped) = tokio::join!(life.run("start"), async {
        life.bench.begins("web").await;
        life.run("stop").await
    });
    stopped.unwrap();
    let failure = started.unwrap_err();
    assert_eq!(failure.code, "operationFailed");
    assert!(failure.message.contains("stopped service web while it started"), "{}", failure.message);
}

/// It stays open, and so does the one whose answer was waited for.
#[tokio::test]
async fn a_stop_that_was_killed_is_not_blamed_for_the_failure_of_a_start() {
    let life = Life::new("l-killed-stop", false).await;
    let _taken = std::net::TcpListener::bind(life.web).unwrap();
    let failure = life.run("start").await.unwrap_err();
    // All that is left of it, and it stays until another command comes.
    switch::note(life.service(), "vm stop", "stopping").unwrap();
    let after = life.run("start").await.unwrap_err();
    assert_eq!(after.code, failure.code);
    let named = "; an earlier vm stop, vm reset or vm delete of service web was still under way, or was cut off";
    assert_eq!(after.message, format!("{}{named}", failure.message));
    // The start has written its own name since.
    assert_eq!(life.run("start").await.unwrap_err().message, failure.message);
}

#[tokio::test]
async fn a_cancelled_start_tells_the_targets_that_it_opened() {
    let bench = Bench::within("l-targets", 20_000).await;
    let silent = Image { app: App { ready_after: None, ..App::default() }, ..Default::default() };
    let silent = bench.engine.image("silent", silent);
    let db = bench.add("db", &bench.app, "idleSeconds: 60").await;
    bench.add("slow", &silent, "").await;
    bench.add("web", &bench.app, "idleSeconds: 60\nconnects: [db, slow]").await;
    let cancel = CancellationToken::new();
    let (answer, ()) = tokio::join!(bench.start_until("web", &cancel), async {
        bench.begins("slow").await;
        cancel.cancel();
    });
    let failure = answer.err().unwrap();
    assert_eq!(failure.code, "cancelled");
    client(db).await.unwrap();
    let told = failure.details.map(|details| details["startedTargets"].clone()).unwrap_or_default();
    let told: Vec<_> = told.as_array().into_iter().flatten().map(|row| (row["name"].clone(), row["result"].clone())).collect();
    assert_eq!(told, [(json!("db"), json!("registered")), (json!("slow"), json!("failed"))]);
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
    // As on macOS, so that a script sees no difference.
    assert_eq!(failure.code, "profileUnavailable");
    let folder = format!("{}, which is therefore not shown: ", life.service().dir().join("logs").display());
    assert!(!failure.message.contains("hunter2") && failure.message.contains(&folder), "{}", failure.message);
}

/// Requirement 12.13. Whatever the engine says to a failed start is in the answer,
/// in the records and in later results.
#[tokio::test]
async fn a_failed_start_does_not_show_a_secret() {
    let life = Life::new("l-start", false).await;
    let text = life.service().config().unwrap().unwrap();
    let text = text.replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]").replace("  rootDisk", "  secrets: {KEY: \"hunter2\"}\n  rootDisk");
    life.service().set_config(&text).unwrap();
    life.bench.engine.fail("POST /containers/", 1, When::Before, How::Status(500, "no such KEY=hunter2 here"));
    let failure = life.run("start").await.unwrap_err();
    let status = life.run("status").await.unwrap();
    for told in [&failure.message, &status["lastResult"]["message"].to_string(), &status["lastOperation"]["error"].to_string()] {
        assert!(told.contains("no such KEY=[redacted] here"), "{told}: {status}");
    }
    let records = std::fs::read_dir(life.service().dir()).unwrap().map(|file| file.unwrap().path());
    for file in records.filter(|path| path.is_file() && !path.ends_with("config.yaml")) {
        assert!(!String::from_utf8_lossy(&std::fs::read(&file).unwrap()).contains("hunter2"), "{}", file.display());
    }
    // The same for a failure that is no run's.
    life.bench.engine.fail("POST /containers/create", 1, When::Before, How::Status(500, "no such KEY=hunter2 here"));
    let failure = life.run("reset").await.unwrap_err();
    let error = life.service().operation().end.unwrap().error;
    for told in [&failure.message, &error] {
        assert!(told.contains("no such KEY=[redacted] here"), "{told}");
    }
}

fn docker(life: &Life) -> Engine {
    life.bench.context("web").engines.engine(&Place::Unix("/docker.sock".into())).unwrap()
}
/// Everything that an answer says, or a failure with its details.
fn text(answer: &Result<Value>) -> String {
    match answer {
        Ok(answer) => answer.to_string(),
        Err(failure) => format!("{} {} {:?}", failure.code, failure.message, failure.details),
    }
}
/// Nothing is registered yet.
async fn unregistered(label: &str) -> Life {
    let (bench, files) = (Bench::new(label).await, TestHome::new(&format!("{label}-f")));
    Life { bench, files, web: free_address(), count: AtomicUsize::new(0) }
}
/// Stopped, of an image with a VOLUME outside of `data`, and the name of that volume.
async fn with_cache(label: &str) -> (Life, String) {
    let life = unregistered(label).await;
    life.bench.engine.image("app", Image { volumes: vec!["/cache".into()], ..Default::default() });
    life.run("replace").await.unwrap();
    life.run("stop").await.unwrap();
    let holdings = life.service().holdings().unwrap().unwrap();
    let cache = holdings.containers.into_values().next().unwrap().anonymous_volumes.remove(0);
    (life, cache)
}
/// `docker create` of a container `theirs` of the user with these volumes.
async fn theirs(life: &Life, volumes: &[&str]) {
    let mounts = volumes.iter().enumerate();
    let mounts: Vec<_> =
        mounts.map(|(at, volume)| json!({"Type": "volume", "Source": volume, "Target": format!("/x{at}")})).collect();
    let body = serde_json::from_value(json!({"Image": "app:latest", "HostConfig": {"Mounts": mounts}})).unwrap();
    docker(life).create("theirs", body).await.unwrap();
}

/// Requirement 13.13. It stays for a container of the user, and Hamn does not
/// look for it again, so the failure of a later step may not swallow it.
#[tokio::test]
async fn a_volume_that_stays_is_named_although_a_later_step_fails() {
    for (operation, fails) in [
        ("purge", "DELETE /volumes/hamn"),
        ("delete", "DELETE /networks/"),
        ("reset", "POST /containers/create"),
        ("replace", "POST /containers/create"),
    ] {
        let (life, cache) = with_cache(&format!("l-kept-{operation}")).await;
        theirs(&life, &[&cache]).await;
        life.bench.engine.fail(fails, 1, When::Before, How::Status(500, "no"));
        let (first, second) = (life.run(operation).await, life.run(operation).await);
        assert!(first.is_err(), "{operation}: {}", text(&first));
        assert!(life.bench.engine.snapshot().volumes.contains_key(&cache), "{operation}");
        let told = [text(&first), text(&second)].join("\n");
        assert!(told.contains(&cache), "{operation}: it stays and is not named: {told}");
    }
}

/// Requirement 12.17. Nothing records which engine and which home it was, and
/// only one of each is asked.
#[tokio::test]
async fn a_purge_without_a_record_says_where_it_looked() {
    let life = Life::new("l-elsewhere", false).await;
    let volume = life.service().names().name(&Object::Volume);
    life.run("forget").await.unwrap();
    let other = FakeEngine::start().await;
    let (engines, request, cancel) = (other.engines(), life.request("purge"), CancellationToken::new());
    let store = life.bench.store.clone();
    let answer = Box::pin(answer(store, &engines, &life.bench.openers, &request, &cancel, None)).await.unwrap();
    assert!(life.bench.engine.snapshot().volumes.contains_key(&volume));
    assert_eq!((&answer["deleted"], &answer["alreadyAbsent"]), (&json!(true), &json!(true)));
    let told = answer["warnings"].to_string();
    let home = life.bench.store.home.to_string();
    for part in ["/docker.sock", home.as_str(), "vm delete --forget", "docker volume ls --filter name=.web.data"] {
        assert!(told.contains(part), "{part:?} is not in: {answer}");
    }
}

/// Requirement 12.17: `--forget` can still read the records, and a later
/// `--purge` can ask the engine.
#[tokio::test]
async fn after_a_forget_the_tag_and_a_volume_without_a_name_are_told() {
    let (life, cache) = with_cache("l-forgot-tag").await;
    let (engine, image) = (docker(&life), life.bench.app.clone());
    let tag = life.service().names().image_tag(&image).unwrap();
    // As after `docker container prune`, which leaves the volume.
    let container = life.bench.engine.snapshot().containers.into_keys().next().unwrap();
    engine.remove(&container).await.unwrap();
    let forgotten = life.run("forget").await.unwrap();
    assert_eq!(forgotten["mayBeLeft"]["anonymousVolumes"], json!([cache]));
    assert_eq!(forgotten["mayBeLeft"]["imageTags"], json!([tag]));
    let there = life.bench.engine.snapshot();
    for network in there.networks.values() {
        engine.remove_network(network).await.unwrap();
    }
    for volume in there.volumes.keys() {
        engine.remove_volume(volume).await.unwrap();
    }
    let failure = life.run("purge").await.unwrap_err();
    assert_eq!(failure.code, "conflict");
    // It can be the last name of an image of the user.
    for part in [format!("docker image rm {tag}"), "has no other name".into()] {
        assert!(failure.message.contains(&part), "{part:?} is not in: {}", failure.message);
    }
    engine.untag(&tag).await.unwrap();
    assert_eq!(life.run("purge").await.unwrap()["alreadyAbsent"], true);
}

/// The service runs in an engine that does not answer, and `--forget` asks none.
#[tokio::test]
async fn a_delete_that_waited_for_a_forget_tells_what_still_runs() {
    let life = Life::new("l-beside", true).await;
    life.bench.engine.off(false);
    let (forgotten, deleted) = tokio::join!(life.run("forget"), async {
        let is_held = async || life.bench.store.try_lock(LockName::Registration).unwrap().is_none();
        until("the forget has the lock", is_held).await;
        life.run("delete").await
    });
    forgotten.unwrap();
    life.bench.engine.on();
    assert!(!life.running().is_empty());
    let deleted = deleted.unwrap();
    assert!(deleted["warnings"].to_string().contains("was not checked"), "{deleted}");
}

/// What a `vm delete --forget` leaves that was killed between its last record and
/// the folder.
#[tokio::test]
async fn an_empty_folder_is_no_service() {
    for (operation, code) in [("delete", None), ("purge", Some("conflict")), ("forget", Some("notFound"))] {
        let life = Life::new(&format!("l-empty-{operation}"), false).await;
        life.run("forget").await.unwrap();
        std::fs::create_dir(life.service().dir()).unwrap();
        let answer = life.run(operation).await;
        match (&answer, code) {
            (Ok(answer), None) => assert!(answer["warnings"].to_string().contains(".web.data"), "{answer}"),
            (Err(failure), Some(code)) => assert_eq!(failure.code, code, "{operation}: {}", failure.message),
            _ => panic!("{operation}: {}", text(&answer)),
        }
        if operation == "purge" {
            assert!(text(&answer).contains("docker volume rm"), "{}", text(&answer));
        }
        assert!(!life.service().dir().exists(), "{operation}");
    }
}

/// Its commands would remove a service that has been registered since, with its
/// data.
#[tokio::test]
async fn a_purge_of_nothing_does_not_name_what_is_registered_meanwhile() {
    let life = unregistered("l-meanwhile").await;
    life.bench.engine.fail("GET /containers/json", 1, When::Before, How::Hold);
    let (purged, applied) = tokio::join!(life.run("purge"), async {
        let asked = async || life.bench.engine.requests().iter().any(|text| text.starts_with("GET /containers/json"));
        until("the purge asks", asked).await;
        let applied = life.run("replace").await;
        life.bench.engine.release();
        applied
    });
    applied.unwrap();
    client(life.web).await.unwrap();
    let failure = purged.unwrap_err();
    assert_eq!(failure.code, "conflict");
    assert!(!failure.message.contains("docker "), "{}", failure.message);
    assert!(failure.message.contains("was registered in the meantime"), "{}", failure.message);
}

/// Requirement 6.7: its container is there with the values, although nothing ran.
#[tokio::test]
async fn a_registration_whose_start_fails_tells_what_inspect_shows() {
    let life = unregistered("l-inspect").await;
    let _taken = std::net::TcpListener::bind(life.web).unwrap();
    let failure = life.run("replace").await.unwrap_err();
    assert!(life.service().is_registered().unwrap());
    let told = failure.details.unwrap()["warnings"].to_string();
    for part in ["docker inspect", "the data volume hamn."] {
        assert!(told.contains(part), "{part:?} is not in: {told}");
    }
}

/// Requirement 12.13, second sentence: neither a value that was replaced nor that
/// of a version that was taken back, which only its own definition names.
#[tokio::test]
async fn the_logs_do_not_show_a_secret_of_an_earlier_version() {
    let life = Life::new("l-old-secret", false).await;
    let plain = life.service().config().unwrap().unwrap();
    let with = |value: &str| {
        let text = plain.replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]");
        text.replace("  rootDisk", &format!("  secrets: {{KEY: \"{value}\"}}\n  rootDisk"))
    };
    life.bench.engine.app(App { prints: b"key=hunter2;\n".to_vec(), ..App::default() });
    life.service().set_config(&with("hunter2")).unwrap();
    life.run("start").await.unwrap();
    life.run("stop").await.unwrap();
    for text in [with("other"), plain.clone()] {
        life.service().set_config(&text).unwrap();
        assert_eq!(life.run("logs").await.unwrap()["lines"], json!(["key=[redacted];"]));
    }
}

/// Requirement 15.4: the distribution was installed after the service was
/// registered, and WSL ignores the case.
#[tokio::test]
async fn the_answers_tell_of_a_distribution_with_the_name_of_the_service() {
    let (bench, wsl) = Bench::in_wsl("l-named").await;
    let life = Life { bench, files: TestHome::new("l-named-f"), web: free_address(), count: AtomicUsize::new(0) };
    let first = life.request("replace");
    let text = std::fs::read_to_string(first.file.as_ref().unwrap()).unwrap();
    std::fs::write(first.file.as_ref().unwrap(), text.replace("profile: default", "profile: Ubuntu")).unwrap();
    wsl.says("docker context inspect", Ok("unix:///var/run/docker.sock\n"));
    let asked = async |request: Request| life.ask(&request, &CancellationToken::new()).await.unwrap()["warnings"].to_string();
    assert!(!asked(first.clone()).await.contains("too"));
    wsl.install("Web");
    let looks = Request { dry_run: true, start: false, ..first.clone() };
    for request in [looks, first, life.request("logs"), life.request("status"), life.request("stop"), life.request("start"), life.request("reset")] {
        let (operation, told) = (request.operation(), asked(request).await);
        assert!(told.contains("a WSL distribution is named Web too") && told.contains("means the service"), "{operation}: {told}");
    }
    // From now on the name means the other one.
    let told = asked(life.request("delete")).await;
    assert!(told.contains("a WSL distribution is named Web too") && told.contains("without the service this name means it"), "{told}");
    assert!(!wsl.asked.lock().unwrap().iter().any(|asked| asked.starts_with("--distribution Web")));
}

/// Requirement 12.13. The words of an engine are cut and lose their control
/// characters before anybody looks for a secret in them.
#[tokio::test]
async fn a_secret_that_an_engine_repeats_in_part_is_not_shown() {
    let long = "hunter2".repeat(200);
    for (label, yaml, message, clear) in [
        ("l-long", long.as_str(), format!("no such KEY={long} here"), "hunter2"),
        ("l-cut", "hunter2-0123456789", format!("{}KEY=hunter2-0123456789", "x".repeat(986)), "hunter2"),
        ("l-tab", "hunter2\\tswordfish", "no such KEY=hunter2\tswordfish here".into(), "swordfish"),
        ("l-lines", "hunter2\\nswordfish", "no such KEY=hunter2\nswordfish here".into(), "swordfish"),
    ] {
        let life = Life::new(label, false).await;
        let text = life.service().config().unwrap().unwrap();
        let text = text.replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]");
        let text = text.replace("  rootDisk", &format!("  secrets: {{KEY: \"{yaml}\"}}\n  rootDisk"));
        life.service().set_config(&text).unwrap();
        let answer = How::Status(500, Box::leak(message.into_boxed_str()));
        life.bench.engine.fail("POST /containers/", 1, When::Before, answer);
        let failure = life.run("start").await.unwrap_err();
        let status = life.run("status").await.unwrap().to_string();
        assert!(failure.message.contains("KEY=[redacted]"), "{label}: {}", failure.message);
        assert!(!failure.message.contains(clear) && !status.contains(clear), "{label}: {} {status}", failure.message);
    }
}

/// An image that was registered by its reference can lose the name that the user
/// gave it, and that of Hamn is its last one then.
#[tokio::test]
async fn a_forget_says_that_the_end_of_the_last_name_is_that_of_the_image() {
    let life = Life::new("l-image", false).await;
    let engine = docker(&life);
    engine.untag("app:latest").await.unwrap();
    let answer = life.run("forget").await.unwrap();
    for name in life.bench.engine.snapshot().containers.keys() {
        engine.remove(name).await.unwrap();
    }
    for tag in answer["mayBeLeft"]["imageTags"].as_array().unwrap() {
        engine.untag(tag.as_str().unwrap()).await.unwrap();
    }
    assert!(engine.image(&life.bench.app).await.unwrap().is_none(), "what the answer tells to do removes it");
    let told = answer["warnings"].to_string();
    assert!(told.contains("docker image rm hamn-service/") && told.contains("removes the image as well"), "{told}");
}

/// Requirement 12.13. A `vm delete` marks the service first, and what fails after
/// that is told with the same care.
#[tokio::test]
async fn a_delete_that_fails_does_not_show_a_secret() {
    let life = Life::new("l-gone", false).await;
    let config = life.service().config().unwrap().unwrap();
    let config = config.replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]").replace("  rootDisk", "  secrets: {KEY: \"hunter2\"}\n  rootDisk");
    life.service().set_config(&config).unwrap();
    life.bench.engine.fail("DELETE /networks/", 1, When::Before, How::Status(500, "no such KEY=hunter2 here"));
    let answer = life.run("delete").await;
    assert!(life.service().is_deleted().unwrap() && answer.is_err());
    let record = std::fs::read_to_string(life.service().dir().join("operation.json")).unwrap();
    for told in [text(&answer), record] {
        assert!(told.contains("no such KEY=[redacted] here"), "{told}");
    }
}

/// A home that comes from a Mac has a folder with the disks for each Docker VM.
#[tokio::test]
async fn a_folder_of_something_else_is_left_alone() {
    let life = unregistered("l-foreign").await;
    let folder = life.service().dir();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("config.yaml"), "kind: Profile\ncpus: 2\n").unwrap();
    std::fs::write(folder.join("disk.img"), "the user's").unwrap();
    std::fs::write(folder.join("service-notes.txt"), "the user's too").unwrap();
    for operation in ["delete", "purge", "forget"] {
        let failure = life.run(operation).await.unwrap_err();
        assert_eq!(failure.code, "conflict", "{operation}: {}", failure.message);
        assert!(failure.message.contains(folder.to_str().unwrap()), "{operation}: {}", failure.message);
        let mut left: Vec<_> = std::fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["config.yaml", "disk.img", "service-notes.txt"], "{operation}");
    }
}

/// The open of a FIFO waits for one who writes, and no time limit would end that.
#[cfg(unix)]
#[tokio::test]
async fn a_file_that_is_no_regular_one_is_refused_at_once() {
    use std::os::unix::ffi::OsStrExt;
    let life = unregistered("l-fifo").await;
    let request = life.request("replace");
    let path = request.file.clone().unwrap();
    std::fs::remove_file(&path).unwrap();
    let name = std::ffi::CString::new(std::ffi::OsStr::new(&path).as_bytes()).unwrap();
    // SAFETY: a string that ends with a zero, which the call only reads.
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let (tell, told) = std::sync::mpsc::channel();
    let handle = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        let _ = tell.send(registration(&request, handle.block_on(async { Instant::now() })).err());
    });
    let failure = told.recv_timeout(Duration::from_secs(20));
    // Lets the open go on that waits.
    drop(std::fs::OpenOptions::new().read(true).write(true).open(&path).unwrap());
    let failure = failure.expect("it waits for a writer").unwrap();
    assert_eq!(failure.code, "invalidRequest");
    assert!(failure.message.contains("is not a regular file"), "{}", failure.message);
}
