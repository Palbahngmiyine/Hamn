use super::*;
use crate::service::{
    address::Opener,
    commands,
    fake_engine::{App, FakeEngine, How, Image as FakeImage, When},
    mesh::Mesh,
    policy::Host,
    resident,
    store::{Record, Replacement, TestHome},
    wake::bench::{Bench, HURRY, client, free_address, until},
};
use bollard::models::ContainerCreateBody;
use futures_util::{StreamExt, stream};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The service `web` of the image `app`; `lines` are further ones of `spec`.
fn file(lines: &str) -> String {
    format!(
        "apiVersion: hamn/v1\nkind: Service\nmetadata: {{name: web}}\nspec:\n  image: {{profile: default, reference: app}}\n  \
         port: 80\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n{lines}"
    )
}
/// With an address, so that a client can ask.
fn open_file(address: std::net::SocketAddr, lines: &str) -> String {
    file(&format!("  listen: \"{address}\"\n  protocol: tcp\n  idleSeconds: 60\n{lines}"))
}
const DATA: &str = "  data: {mountPoint: /data, sizeGiB: 1}\n";

fn request(file: &str) -> Request {
    Request {
        definition: file.into(),
        folder: std::env::temp_dir(),
        dry_run: false,
        start: false,
        until: tokio::time::Instant::now() + Duration::from_secs(600),
    }
}
async fn asked(bench: &Bench, request: Request) -> Result<Value> {
    apply(&bench.context("web"), &bench.openers, request, &CancellationToken::new(), None).await
}
async fn applied(bench: &Bench, file: &str) -> Result<Value> {
    asked(bench, request(file)).await
}
async fn started(bench: &Bench, file: &str) -> Result<Value> {
    asked(bench, Request { start: true, ..request(file) }).await
}
async fn looked(bench: &Bench, file: &str) -> Result<Value> {
    asked(bench, Request { dry_run: true, ..request(file) }).await
}
async fn deleted(bench: &Bench, purge: bool) -> Result<Value> {
    commands::delete(&bench.context("web"), &bench.openers, purge, &CancellationToken::new()).await
}
async fn reset(bench: &Bench) -> Result<Value> {
    commands::reset(&bench.context("web"), &bench.openers, &CancellationToken::new()).await
}
async fn forgotten(bench: &Bench) -> Result<Value> {
    commands::forget(&bench.context("web"), &bench.openers, &CancellationToken::new()).await
}
/// All of it, to search in.
fn warnings(answer: &Value) -> String {
    answer["warnings"].as_array().into_iter().flatten().map(|one| one.as_str().unwrap()).collect::<Vec<_>>().join("\n")
}
fn says(text: &str, parts: &[&str]) {
    for part in parts {
        assert!(text.contains(part), "{part:?} is not in: {text}");
    }
}
/// The data volume of `web` and its lines.
fn data(engine: &FakeEngine, bench: &Bench) -> Option<Vec<String>> {
    engine.snapshot().volumes.get(&volume(bench)).cloned()
}
fn volume(bench: &Bench) -> String {
    bench.store.service("web").unwrap().names().name(&Object::Volume)
}
/// With data that the service has written: one line for each start.
async fn with_data(label: &str) -> Bench {
    let bench = Bench::new(label).await;
    started(&bench, &file(DATA)).await.unwrap();
    bench.stop("web").await.unwrap();
    assert_eq!(data(&bench.engine, &bench).unwrap().len(), 1);
    bench
}
/// The request for a container of the service, not of a probe.
fn creates(bench: &Bench) -> String {
    let service = bench.store.service("web").unwrap();
    let name = service.names().name(&Object::Service(Number::new("0").unwrap()));
    format!("POST /containers/create?name={}", name.strip_suffix('0').unwrap())
}
fn containers(bench: &Bench) -> Vec<String> {
    bench.engine.snapshot().containers.into_keys().collect()
}

/// None of them asks an engine: there is none.
#[tokio::test]
async fn what_cannot_be_is_refused_before_anything_is_made() {
    let home = TestHome::new("a-refused");
    let store = home.store.clone();
    let context = Context {
        store: store.clone(),
        engines: Default::default(),
        mesh: Mesh::Sockets(store),
        name: "web".into(),
        making: Default::default(),
    };
    let build = |lines: &str| file("").replace("reference: app", &format!("build: {{context: .{lines}}}"));
    // The codes of macOS: `conflict` for what another service or a record rules out.
    for (file, code, why) in [
        (file("").replace("name: web", "name: db"), "invalidRequest", "service db"),
        (file("").replace("  port: 80\n", ""), "invalidRequest", "port"),
        (build(", dockerfile: hamn-has-no-such-file"), "invalidRequest", "hamn-has-no-such-file"),
        (file("  connects: [db]\n"), "conflict", "db"),
        (file("  secretEnv: [HAMN_TEST_IS_NOT_SET]\n"), "invalidRequest", "HAMN_TEST_IS_NOT_SET"),
    ] {
        let answer = apply(&context, &Openers::default(), request(&file), &CancellationToken::new(), None).await;
        let failure = answer.unwrap_err();
        assert_eq!(failure.code, code, "{}\n{file}", failure.message);
        says(&failure.message, &[why]);
        assert_eq!(failure.details.unwrap(), switch::details("definition"));
        assert!(!context.store.root.exists());
    }
}

/// Requirement 11.16.
#[tokio::test]
async fn socket_path() {
    let bare = TestHome::new("a-path").store.service("w").unwrap().dir().join("mesh.sock").as_os_str().len();
    let home = TestHome::new(&format!("a-path{}", "x".repeat(100_usize.saturating_sub(bare))));
    let store = home.store.clone();
    let mut context = Context {
        store: store.clone(),
        engines: Default::default(),
        mesh: Mesh::Sockets(store),
        name: "w".into(),
        making: Default::default(),
    };
    let long = 107 - context.service().dir().join("mesh.sock").as_os_str().len() + 1;
    for (name, fits) in [("w".repeat(long), true), ("w".repeat(long + 1), false)] {
        // On Windows a service has pipes, whose names have no folder in them.
        let fits = fits || cfg!(windows);
        assert_eq!(fits_sockets(context.store.service(&name).unwrap()).is_ok(), fits, "{long}");
        context.name = name;
    }
    if cfg!(windows) {
        return;
    }
    let file = file("").replace("name: web", &format!("name: {}", context.name));
    let failure = apply(&context, &Openers::default(), request(&file), &CancellationToken::new(), None).await.unwrap_err();
    assert_eq!(failure.code, "invalidRequest");
    says(&failure.message, &["use a shorter name"]);
    assert!(!context.store.root.exists());
}

/// Requirement 14.7, before anything is made.
#[tokio::test]
async fn at_login_needs_a_manager() {
    let bench = Bench::new("a-login").await;
    let process = Opener::Resident(resident::Client::new(bench.store.clone()));
    let openers = Openers { instead: Some(process) };
    let login = file("  atLogin: true\n");
    let answer = apply(&bench.context("web"), &openers, request(&login), &CancellationToken::new(), None).await;
    // Windows itself starts that process at the login (requirement 15.5).
    if cfg!(windows) {
        assert_eq!(answer.unwrap()["action"], "create");
        assert!(bench.store.service("web").unwrap().spec().unwrap().unwrap().at_login);
        return;
    }
    let failure = answer.unwrap_err();
    assert_eq!(failure.code, "unsupportedOnPlatform", "{}", failure.message);
    says(&failure.message, &["systemd user manager"]);
    assert!(!bench.store.service("web").unwrap().dir().exists() && bench.engine.requests().is_empty());
}

/// Requirement 13.25: there is no real engine like it to try.
#[tokio::test]
async fn no_memory_limit_is_refused() {
    let bench = Bench::new("a-nolimit").await;
    bench.engine.info("MemoryLimit", false.into());
    for answer in [applied(&bench, &file("")).await, looked(&bench, &file("")).await] {
        says(&answer.unwrap_err().message, &["cannot limit the memory"]);
    }
    assert!(!bench.store.service("web").unwrap().dir().exists() && containers(&bench).is_empty());
}

/// Requirement 12.15.
#[tokio::test]
async fn an_image_that_cannot_run_is_refused_unless_the_definition_has_the_command() {
    let bench = Bench::new("a-image").await;
    bench.engine.image("app", FakeImage { architecture: "amd64", ..Default::default() });
    let failure = applied(&bench, &file("")).await.unwrap_err();
    assert_eq!(failure.message, "the image is for linux/amd64, and the engine runs linux/arm64");
    assert_eq!(failure.details.unwrap()["stage"], "convert");
    let told = looked(&bench, &file("")).await.unwrap();
    assert_eq!((&told["image"]["id"], &told["image"]["checked"]), (&Value::Null, &json!(true)));
    says(&warnings(&told), &["vm apply would be refused: the image is for linux/amd64"]);

    bench.engine.image("app", FakeImage { has_command: false, ..Default::default() });
    says(&applied(&bench, &file("")).await.unwrap_err().message, &["neither ENTRYPOINT nor CMD"]);
    assert!(containers(&bench).is_empty() && !bench.store.service("web").unwrap().dir().exists());
    applied(&bench, &file("  args: [serve]\n")).await.unwrap();
}

#[tokio::test]
async fn registers_once() {
    let bench = Bench::new("a-once").await;
    let service = bench.store.service("web").unwrap();
    let answer = applied(&bench, &file("")).await.unwrap();
    assert_eq!((&answer["action"], &answer["changes"], &answer["dryRun"]), (&json!("create"), &json!([]), &json!(false)));
    assert_eq!(answer["version"], json!(service.version().unwrap()));
    assert_eq!(answer["engine"]["place"], json!(service.holdings().unwrap().unwrap().place.to_string()));
    assert_eq!(answer["notApplied"][0], json!({"setting": "rootGiB", "applied": null}));
    assert!(answer["started"].is_null() && answer["address"].is_null());
    let made = bench.engine.snapshot();
    assert_eq!((made.containers.len(), made.networks.len()), (1, 1));
    // Without the temporary names of a build, and with the one that keeps it.
    let tag = service.names().image_tag(&bench.app).unwrap();
    assert!(made.tags.contains(&tag), "{:?}", made.tags);
    let again = applied(&bench, &file("")).await.unwrap();
    assert_eq!((&again["action"], &again["version"]), (&json!("none"), &answer["version"]));
    assert_eq!(bench.engine.snapshot(), made);
}

/// With a definition that is there already: a stopped service, one that is on,
/// and one that is on with `--start`.
#[tokio::test]
async fn unchanged() {
    let bench = Bench::new("a-same").await;
    let address = free_address();
    let text = open_file(address, "");
    applied(&bench, &text).await.unwrap();
    let there = containers(&bench);
    let answer = started(&bench, &text).await.unwrap();
    assert_eq!((&answer["action"], &answer["started"]), (&json!("none"), &json!(true)));
    assert_eq!(answer["address"], json!(address.to_string()));
    client(address).await.unwrap();
    // It may be on, since nothing is done to it.
    assert_eq!(applied(&bench, &text).await.unwrap()["action"], "none");
    let answer = started(&bench, &text).await.unwrap();
    assert_eq!((&answer["action"], &answer["started"]), (&json!("none"), &json!(false)));
    client(address).await.unwrap();
    let web = bench.container("web");
    assert_eq!((containers(&bench).len() >= there.len(), web.0, web.1.len()), (true, true, 1), "one start");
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
    let applied = apply(&context, &bench.openers, request(&file("")), &cancel, None);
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

/// A cancel while the engine makes a container, each of them in turn: what comes
/// late is gone when the command ends, and nothing is registered.
#[tokio::test]
async fn a_cancel_leaves_nothing_that_comes_late() {
    let mut cancelled = 0;
    for nth in 1.. {
        let bench = Bench::new(&format!("a-cancel{nth}")).await;
        let context = bench.context("web");
        const CREATE: &str = "POST /containers/create";
        bench.engine.fail(CREATE, nth, When::Before, How::Hold);
        let cancel = CancellationToken::new();
        let is_over = CancellationToken::new();
        let applied = async {
            let answer = apply(&context, &bench.openers, request(&file("")), &cancel, None).await;
            is_over.cancel();
            answer
        };
        let cancels = async {
            let count = || bench.engine.requests().iter().filter(|text| text.starts_with(CREATE)).count();
            until("held or over", async || count() == nth || is_over.is_cancelled()).await;
            cancel.cancel();
            tokio::time::sleep(Duration::from_millis(50)).await;
            bench.engine.release();
            count() == nth
        };
        let (answer, was_held) = tokio::join!(applied, cancels);
        if !was_held {
            answer.unwrap();
            break;
        }
        assert_eq!(answer.unwrap_err().code, "cancelled", "container {nth}");
        let left = bench.engine.snapshot();
        assert!(left.containers.is_empty() && left.networks.is_empty(), "container {nth}: {left:?}");
        assert!(!context.service().dir().exists(), "container {nth}");
        cancelled = nth;
    }
    assert!(cancelled >= 5, "only {cancelled} containers");
}

/// Without service-engine.json nobody knows where the container and the data
/// are, so nothing says that they were deleted. After a `vm delete` the data
/// are still there.
#[tokio::test]
async fn a_delete_without_its_engine_record_claims_nothing() {
    let bench = with_data("a-noengine").await;
    let record = bench.store.service("web").unwrap().dir().join("service-engine.json");
    for was_deleted in [false, true] {
        if was_deleted {
            deleted(&bench, false).await.unwrap();
        }
        std::fs::remove_file(&record).unwrap();
        for purge in [true, false] {
            let failure = deleted(&bench, purge).await.unwrap_err();
            assert_eq!(failure.code, "recordInvalid", "deleted before {was_deleted}, purge {purge}");
            says(&failure.message, &["nothing was removed", "vm delete --forget"]);
            assert!(data(&bench.engine, &bench).is_some() && record.with_file_name("config.yaml").exists());
        }
        let told = forgotten(&bench).await.unwrap();
        says(&warnings(&told), &["whose address is not known", "docker volume ls"]);
        let answer = applied(&bench, &file(DATA)).await.unwrap();
        says(&warnings(&answer), &["was there from an earlier registration"]);
    }

    std::fs::remove_file(&record).unwrap();
    let before = bench.engine.snapshot();
    assert_eq!(applied(&bench, &file(DATA)).await.unwrap_err().code, "recordInvalid");
    assert_eq!(bench.engine.snapshot(), before);
}

/// Requirements 12.18 and 13.16: the dry run and the change say the same, and
/// neither the volume nor what is in it is touched.
#[tokio::test]
async fn env_change_says_lost() {
    let bench = with_data("a-env").await;
    let (before, change) = (bench.engine.snapshot(), file(&format!("{DATA}  env: {{MODE: fast}}\n")));
    let told = looked(&bench, &change).await.unwrap();
    assert_eq!((&told["action"], &told["rootDisk"]), (&json!("configure"), &json!("replaced")));
    says(&warnings(&told), &["the container is replaced, since env changes: every file written outside the data volume is lost"]);
    assert_eq!(bench.engine.snapshot(), before);

    let answer = applied(&bench, &change).await.unwrap();
    assert_eq!((&answer["action"], &answer["changes"][0]["key"]), (&json!("configure"), &json!("env")));
    says(&warnings(&answer), &["env changed, so the container is a new one: every file written outside the data volume is lost"]);
    assert!(!warnings(&answer).contains("is new"), "{}", warnings(&answer));
    let after = bench.engine.snapshot();
    assert_eq!((after.volumes, after.networks, after.tags), (before.volumes, before.networks, before.tags));
    assert_eq!(after.containers.len(), 1);
    assert_eq!(bench.container("web"), (false, Vec::new()));

    // Limits keep the container.
    let answer = applied(&bench, &change.replace("memoryMiB: 128", "memoryMiB: 256")).await.unwrap();
    assert!(!warnings(&answer).contains("lost"), "{}", warnings(&answer));
    assert_eq!(bench.engine.snapshot().containers, after.containers);
}

/// Requirement 12.4.
#[tokio::test]
async fn a_dry_run_makes_and_writes_nothing() {
    let bench = Bench::new("a-dry").await;
    let address = free_address();
    let before = bench.engine.snapshot();
    let told = looked(&bench, &open_file(address, DATA)).await.unwrap();
    for (member, value) in [
        ("action", json!("create")),
        ("rootDisk", json!("created")),
        ("dryRun", json!(true)),
        ("version", Value::Null),
        ("image", json!({"id": bench.app, "checked": true, "reason": null})),
    ] {
        assert_eq!(told[member], value, "{member}");
    }
    assert_eq!(told["definition"]["data"]["mountPoint"], "/data");
    assert_eq!(told["definitionVersion"].as_str().unwrap().len(), 64);
    says(&warnings(&told), &["would be made", "memory for the service was not checked"]);
    assert_eq!(bench.engine.snapshot(), before);
    assert!(!bench.store.root.join("web").exists());

    // Of one that runs, with an image that is not there.
    started(&bench, &open_file(address, DATA)).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let record = |file: &str| std::fs::read(service.dir().join(file)).unwrap();
    let records = || ["config.yaml", "service-engine.json", "operation.json"].map(record);
    let (there, written, asked) = (bench.engine.snapshot(), records(), bench.engine.requests().len());
    let far = open_file(address, DATA).replace("reference: app", "reference: far");
    let told = looked(&bench, &far).await.unwrap();
    assert_eq!((&told["action"], &told["rootDisk"]), (&json!("configure"), &json!("unknown")));
    assert_eq!((&told["image"]["id"], &told["image"]["checked"]), (&Value::Null, &json!(true)));
    // Which image it will be is not known, and so not told as a change.
    assert_eq!(told["changes"], json!([{"key": "image.reference", "from": "app", "to": "far"}]));
    assert_eq!(told["version"], json!(service.version().unwrap()));
    says(&warnings(&told), &["is running", "up to 242 s", "the data volume is not rolled back", "if this is another image",
        "vm apply would be refused: the Docker Engine has no image far", "docker pull far"]);
    assert_eq!((bench.engine.snapshot(), records()), (there, written));
    let changing: Vec<_> = bench.engine.requests()[asked..].iter().filter(|text| !text.starts_with("GET ")).cloned().collect();
    assert_eq!(changing, Vec::<String>::new());
    client(address).await.unwrap();

    // And so it is.
    let failure = started(&bench, &far).await.unwrap_err();
    assert_eq!((failure.code.as_str(), &failure.details.unwrap()["stage"]), ("notFound", &json!("build")));
    client(address).await.unwrap();
    bench.engine.image("far", FakeImage::default());
    let answer = started(&bench, &far).await.unwrap();
    assert_eq!(answer["changes"].as_array().unwrap().len(), 2, "{answer}");
    says(&warnings(&answer), &["the image changed, so the container is a new one"]);
    assert_ne!(service.spec().unwrap().unwrap().image_id, bench.app);
    client(address).await.unwrap();
}

/// Requirement 12.4: also a mere question would start an engine whose socket
/// systemd holds.
#[cfg_attr(windows, ignore = "no pipe starts its engine; a distribution does: a_service_is_registered_in_the_engine_of_a_distribution")]
#[tokio::test]
async fn an_engine_that_is_off_is_not_started() {
    let bench = Bench::new("a-asleep").await;
    let mut context = bench.context("web");
    context.engines.waiting = vec![chosen(System::Linux).unwrap()];
    let asked = bench.engine.requests().len();
    for dry_run in [true, false] {
        let request = Request { dry_run, ..request(&file("")) };
        let failure = apply(&context, &bench.openers, request, &CancellationToken::new(), None).await.unwrap_err();
        assert_eq!(failure.code, "dockerUnreachable", "{}", failure.message);
        says(&failure.message, &["is off"]);
    }
    assert_eq!(bench.engine.requests()[asked..], Vec::<String>::new());
    assert!(!context.service().dir().exists());
}

/// Requirement 12.10.
#[cfg(unix)]
#[tokio::test]
async fn the_example_can_be_registered_as_it_is() {
    let bench = Bench::new("a-example").await;
    bench.engine.registry("made", FakeImage { labels: label_of_a_build(), ..Default::default() });
    let folder = std::fs::canonicalize(bench.store.root.parent().unwrap()).unwrap().join("example");
    std::fs::create_dir_all(&folder).unwrap();
    let schema = commands::schema(Host::Posix).unwrap();
    let text = |member: &str| schema["example"][member].as_str().unwrap().to_owned();
    std::fs::write(folder.join("Dockerfile"), text("dockerfile")).unwrap();
    std::fs::write(folder.join("docker"), BUILDS).unwrap();
    std::fs::set_permissions(folder.join("docker"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut context = bench.context("web");
    context.engines.program = folder.join("docker").into();
    let request = Request { folder, ..request(&text("definition")) };
    let answer = apply(&context, &bench.openers, request, &CancellationToken::new(), None).await.unwrap();
    assert_eq!(answer["action"], "create");
    assert!(context.service().is_registered().unwrap());
}

/// Requirement 7.10: everything that makes a new container loses them, and so
/// says also the dry run.
#[tokio::test]
async fn what_the_image_keeps_outside_of_data_is_told_with_every_change_that_loses_it() {
    let bench = Bench::new("a-volumes").await;
    bench.engine.image("app", FakeImage { volumes: vec!["/data/sub".into(), "/data/".into(), "/var/cache".into()], ..Default::default() });
    let more = |lines: &str| file(&format!("{DATA}{lines}"));
    for (text, is_new) in [
        (more(""), true),
        (more("").replace("memoryMiB: 128", "memoryMiB: 256"), false),
        (more("  env: {A: c}\n"), true),
    ] {
        for answer in [looked(&bench, &text).await, applied(&bench, &text).await] {
            let told = warnings(&answer.unwrap());
            // The engine gives the folder below that of `data` a volume of its own.
            for lost in ["/var/cache (VOLUME)", "/data/sub (VOLUME)"] {
                assert_eq!(told.contains(lost), is_new, "{lost}: {told}");
            }
            assert!(!told.contains("/data (VOLUME)"), "{told}");
            if is_new {
                says(&told, &["image, rootGiB, env, secretEnv, command, args, connects", "vm reset and vm delete"]);
            }
        }
    }
}

/// Requirement 11.4: also without `listen`, and only where it is so.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn who_reaches_the_container_by_its_address_is_told() {
    let boot = crate::service::clock::boot().unwrap();
    let elsewhere = "00000000-0000-4000-8000-000000000002";
    for (label, boot, rootless, is_reached) in [
        ("a-ip", boot.as_str(), None, true),
        ("a-ip-vm", elsewhere, None, false),
        // Its networks are not those of the computer.
        ("a-ip-less", boot.as_str(), Some(false), false),
    ] {
        let bench = Bench::new(label).await;
        bench.engine.says("machine", &format!("boot_id {boot}\nmem_available_kib 1048576\n"), Some(0));
        if let Some(reached) = rootless {
            bench.engine.rootless(reached);
            bench.engine.info("SecurityOptions", json!(["name=rootless"]));
        }
        let told = warnings(&applied(&bench, &file("")).await.unwrap());
        assert_eq!(told.contains("connect to the container of service web by its IP address"), is_reached, "{label}: {told}");
    }
}

/// Without the build nobody knows whether anything changes. Its check fails here
/// for want of the Docker CLI, which is told and is no failure.
#[tokio::test]
async fn a_dry_run_of_a_build_says_what_only_the_build_tells() {
    let bench = Bench::new("a-drybuild").await;
    let folder = std::fs::canonicalize(bench.store.root.parent().unwrap()).unwrap().join("src");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("Dockerfile"), "FROM scratch\n").unwrap();
    let text = file("").replace("reference: app", "build: {context: src, args: {TOKEN: abc123}}");
    let mut context = bench.context("web");
    context.engines.program = "hamn-has-no-such-program".into();
    let ask = async |dry_run| {
        let request = Request { folder: folder.parent().unwrap().into(), dry_run, ..request(&text) };
        apply(&context, &bench.openers, request, &CancellationToken::new(), None).await
    };
    let told = ask(true).await.unwrap();
    assert_eq!((&told["action"], &told["image"]["checked"]), (&json!("create"), &json!(false)));
    assert_eq!(told["definition"]["image"]["build"]["args"], json!(["TOKEN"]));
    assert!(told["buildCheck"].is_object() && !told.to_string().contains("abc123"), "{told}");
    let failure = ask(false).await.unwrap_err();
    assert_eq!(failure.details.unwrap()["stage"], "build");
    assert!(!context.service().dir().exists());

    // As if it had been built once.
    applied(&bench, &file("")).await.unwrap();
    let mut stored = Definition::parse(wake::host(&bench.store), text.as_bytes()).unwrap();
    folders::resolve(&mut stored, folder.parent().unwrap(), Some(&bench.store.root), bench.store.system).unwrap();
    stored.set(field("stored.imageId"), &bench.app).unwrap();
    stored.set(field("stored.rootDisk"), "root-7.img").unwrap();
    context.service().set_config(&replace::text(&stored).unwrap()).unwrap();
    let told = ask(true).await.unwrap();
    assert_eq!((&told["action"], &told["rootDisk"]), (&json!("unknown"), &json!("unknown")));
    assert_eq!(told["changes"], json!([]));
    says(&warnings(&told), &["known only after the build", "if this is another image"]);
}

/// Requirement 13.16: a volume that is ours by its labels is used and said; one
/// that is not ours is not touched.
#[tokio::test]
async fn volume_without_record() {
    // Ended between making the volume and recording it, or after `--forget`.
    for forget in [true, false] {
        let bench = with_data(if forget { "a-forgot" } else { "a-norecord" }).await;
        let before = data(&bench.engine, &bench);
        if forget {
            forgotten(&bench).await.unwrap();
        } else {
            deleted(&bench, false).await.unwrap();
            bench.store.service("web").unwrap().update_holdings(|holdings| holdings.volume = None).unwrap();
        }
        assert_eq!(data(&bench.engine, &bench), before);
        let answer = applied(&bench, &file(DATA)).await.unwrap();
        says(&warnings(&answer), &["from an earlier registration, and its contents are used", &volume(&bench)]);
        assert_eq!(data(&bench.engine, &bench), before);
        assert!(bench.store.service("web").unwrap().holdings().unwrap().unwrap().volume.is_some());
    }
    let bench = Bench::new("a-foreign").await;
    let engine = bench.engine.engines().engine(&Place::Unix("/run/docker.sock".into())).unwrap();
    engine.create_volume(&volume(&bench), Default::default()).await.unwrap();
    let failure = applied(&bench, &file(DATA)).await.unwrap_err();
    assert_eq!(failure.code, "conflict");
    says(&failure.message, &["is not the data of service web", "docker volume rm"]);
    assert!(data(&bench.engine, &bench).is_some() && containers(&bench).is_empty());
}

/// Requirement 13.16: only what was recorded is the data of a service that is
/// registered. After a `vm delete` a volume with its labels is used and said.
#[tokio::test]
async fn another_volume_is_not_the_data_of_a_registered_service() {
    let bench = with_data("a-swapped").await;
    let service = bench.store.service("web").unwrap();
    let engine = bench.docker("web").await;
    engine.remove(&containers(&bench)[0]).await.unwrap();
    engine.remove_volume(&volume(&bench)).await.unwrap();
    let mut labels = objects::labels(service, &Object::Volume);
    labels.insert("dev.hamn.volume".into(), "another".into());
    engine.create_volume(&volume(&bench), labels).await.unwrap();
    let recorded = || service.holdings().unwrap().unwrap().volume.unwrap().value;
    let (before, config) = (recorded(), service.config().unwrap());
    let change = file(&format!("{DATA}  env: {{A: b}}\n"));
    for answer in [applied(&bench, &change).await, started(&bench, &change).await] {
        let failure = answer.unwrap_err();
        assert_eq!(failure.code, "conflict");
        says(&failure.message, &["is not the data of service web", &volume(&bench)]);
        assert_eq!((recorded(), service.config().unwrap()), (before.clone(), config.clone()));
        assert!(containers(&bench).is_empty());
    }
    deleted(&bench, false).await.unwrap();
    says(&warnings(&applied(&bench, &change).await.unwrap()), &["from an earlier registration, and its contents are used"]);
    assert_eq!(recorded(), "another");
}

/// Requirement 12.17: whatever ends the use of an image by a service, the engine
/// keeps an image that Hamn did not build. The name that Hamn gave it can be the
/// last one that it has.
#[tokio::test]
async fn an_image_of_the_user_outlives_its_last_name() {
    for (way, by_id) in [("delete", true), ("purge", false), ("change", false), ("fails", true), ("moves", false)] {
        let bench = Bench::new(&format!("a-image-{way}")).await;
        let engine = bench.context("web").engines.engine(&Place::Unix("/run/docker.sock".into())).unwrap();
        let other = bench.engine.image("other", FakeImage::default());
        let text = if by_id { file("").replace("reference: app", &format!("reference: \"{}\"", bench.app)) } else { file("") };
        if by_id {
            engine.tag(&other, "app:latest").await.unwrap();
        }
        if way == "fails" {
            bench.engine.fail(&creates(&bench), 1, When::Before, How::Status(500, "no space left"));
            applied(&bench, &text).await.unwrap_err();
        } else {
            applied(&bench, &text).await.unwrap();
        }
        if !by_id {
            // `docker build --tag app` of a later version.
            engine.tag(&other, "app:latest").await.unwrap();
        }
        match way {
            "delete" | "purge" => drop(deleted(&bench, way == "purge").await.unwrap()),
            "change" => drop(applied(&bench, &text).await.unwrap()),
            "moves" => drop(started(&bench, &text).await.unwrap()),
            _ => {}
        }
        assert!(engine.image(&bench.app).await.unwrap().is_some(), "{way}: the image of the user is gone");
        let tags = bench.engine.snapshot().tags;
        let kept = usize::from(way == "change" || way == "moves");
        assert_eq!(tags.iter().filter(|tag| tag.starts_with("hamn-service/")).count(), kept, "{way}: {tags:?}");
    }
}

/// Ends `command` as a kill does, once the engine has given a tag to an empty image.
async fn killed_at_an_empty_image(bench: &Bench, command: impl Future<Output = Result<Value>>) {
    bench.engine.fail("POST /images/create?fromSrc", 1, When::After, How::Hold);
    let engine = bench.docker("web").await;
    let is_given = async || !engine.labelled_images().await.unwrap().is_empty();
    tokio::select! {
        answer = command => panic!("it was not held: {answer:?}"),
        () = until("the tag is given to an empty image", is_given) => {}
    }
}
/// Nobody else removes an empty image that has lost its name.
#[tokio::test]
async fn a_kill_between_the_two_steps_of_a_tag_leaves_no_empty_image() {
    for way in ["delete", "purge", "apply", "change", "back"] {
        let bench = Bench::new(&format!("a-kill-{way}")).await;
        bench.engine.image("other", FakeImage { user: "7".into(), ..FakeImage::default() });
        let other = file("").replace("reference: app", "reference: other");
        applied(&bench, &file("")).await.unwrap();
        let engine = bench.docker("web").await;
        match way {
            "delete" | "purge" | "apply" => killed_at_an_empty_image(&bench, deleted(&bench, way == "purge")).await,
            _ => killed_at_an_empty_image(&bench, applied(&bench, &other)).await,
        }
        match way {
            "delete" | "purge" => drop(deleted(&bench, way == "purge").await.unwrap()),
            "change" => drop(applied(&bench, &other).await.unwrap()),
            // This gives the tag back to the first image.
            _ => drop(applied(&bench, &file("")).await.unwrap()),
        }
        assert_eq!(engine.labelled_images().await.unwrap(), [], "{way}");
        if way != "delete" && way != "purge" {
            deleted(&bench, false).await.unwrap();
        }
        assert_eq!(engine.labelled_images().await.unwrap(), [], "{way}, then deleted");
        assert!(engine.image(&bench.app).await.unwrap().is_some(), "{way}: the image of the user is gone");
    }
}
/// Requirement 12.17: the engine can do late what a killed command asked for. The
/// next one has given the tag back to the image of the user by then, and it is the
/// only name that this has. Also with an engine whose empty image Hamn does not know.
#[tokio::test]
async fn a_late_removal_of_an_empty_image_takes_no_image_of_the_user() {
    const REMOVAL: &str = "DELETE /images/";
    for (way, is_known) in [("delete", true), ("apply", true), ("delete", false)] {
        let bench = Bench::new(&format!("a-late-{way}-{is_known}")).await;
        if !is_known {
            bench.engine.shows_empty_images_otherwise();
        }
        let other = bench.engine.image("other", FakeImage::default());
        let text = file("").replace("reference: app", &format!("reference: \"{}\"", bench.app));
        applied(&bench, &text).await.unwrap();
        let engine = bench.docker("web").await;
        engine.tag(&other, "app:latest").await.unwrap();
        if way == "apply" {
            killed_at_an_empty_image(&bench, deleted(&bench, false)).await;
        }
        let asked = bench.engine.requests().len();
        let request = async |start: &str| {
            let mut found = None;
            until(start, async || {
                found = bench.engine.requests()[asked..].iter().find(|one| one.starts_with(start)).cloned();
                found.is_some()
            })
            .await;
            found.unwrap()
        };
        bench.engine.fail(REMOVAL, 1, When::Before, How::Hold);
        let killed = async {
            match way {
                "delete" => deleted(&bench, false).await,
                _ => applied(&bench, &text).await,
            }
        };
        let late = tokio::select! {
            answer = killed => panic!("{way} was not held: {answer:?}"),
            late = request(REMOVAL) => late,
        };

        // Until its container exists, nothing but the tag keeps the image.
        let creates = creates(&bench);
        bench.engine.fail(&creates, 1, When::Before, How::Hold);
        let (answer, ()) = tokio::join!(applied(&bench, &text), async {
            request(&creates).await;
            assert_eq!(engine.image(&bench.app).await.unwrap().map(|image| image.id), Some(bench.app.clone()));
            let mut stream = tokio::net::TcpStream::connect(bench.engine.address()).await.unwrap();
            stream.write_all(format!("{late} HTTP/1.1\r\nHost: docker\r\n\r\n").as_bytes()).await.unwrap();
            stream.read_to_end(&mut Vec::new()).await.unwrap();
            bench.engine.release();
        });
        assert!(engine.image(&bench.app).await.unwrap().is_some(), "{way}: the image of the user is gone after {late}");
        answer.unwrap_or_else(|failure| panic!("{way}: {}", failure.message));
        assert_eq!(engine.labelled_images().await.unwrap(), [], "{way}");
    }
}
/// The engine keeps it then, and that stops neither command.
#[tokio::test]
async fn an_empty_image_that_the_user_needs_stays() {
    for (by_name, next) in [(true, "delete"), (false, "delete"), (true, "apply"), (false, "apply")] {
        let what = format!("{next}, by {}", if by_name { "name" } else { "a container" });
        let bench = Bench::new(&format!("a-needs-{by_name}-{next}")).await;
        applied(&bench, &file("")).await.unwrap();
        let engine = bench.docker("web").await;
        killed_at_an_empty_image(&bench, deleted(&bench, false)).await;
        let (empty, _) = engine.labelled_images().await.unwrap().remove(0);
        if by_name {
            engine.tag(&empty, "theirs:1").await.unwrap();
        } else {
            let body = ContainerCreateBody { image: Some(empty.clone()), cmd: Some(vec!["/x".into()]), ..Default::default() };
            engine.create("theirs", body).await.unwrap();
        }
        let answer = if next == "delete" { deleted(&bench, false).await } else { applied(&bench, &file("")).await };
        answer.unwrap_or_else(|failure| panic!("{what}: {}", failure.message));
        assert!(engine.image(&empty).await.unwrap().is_some(), "{what}");
        assert!(engine.image(&bench.app).await.unwrap().is_some(), "{what}");
    }
}
/// Requirement 12.17: what is almost the empty image of Hamn is an image of the user.
#[tokio::test]
async fn only_the_empty_image_of_hamn_goes_with_a_tag() {
    let bench = Bench::new("a-image-almost").await;
    applied(&bench, &file("")).await.unwrap();
    let engine = bench.docker("web").await;
    let more = [label_of_a_build(), [("a".to_owned(), "b".to_owned())].into()].into_iter().flatten().collect();
    let empty = FakeImage { has_command: false, labels: label_of_a_build(), is_import_of_nothing: true, ..Default::default() };
    for (what, image, goes) in [
        ("empty", empty.clone(), true),
        ("files", FakeImage { is_import_of_nothing: false, ..empty.clone() }, false),
        ("a command", FakeImage { has_command: true, ..empty.clone() }, false),
        ("a user", FakeImage { user: "7".into(), ..empty.clone() }, false),
        ("a volume", FakeImage { volumes: vec!["/a".into()], ..empty.clone() }, false),
        ("another label", FakeImage { labels: more, ..empty.clone() }, false),
        ("no label", FakeImage { labels: Default::default(), ..empty.clone() }, false),
    ] {
        let id = bench.engine.image("almost", image);
        assert_eq!(engine.drop_tag("almost:latest", |_| false).await, Ok(None), "{what}");
        assert!(engine.image("almost:latest").await.unwrap().is_none(), "{what}");
        assert_eq!(engine.image(&id).await.unwrap().is_none(), goes, "{what}");
    }
}

/// Every image that is built from one of Hamn's has its label, and so has one of
/// `docker commit`.
#[tokio::test]
async fn a_label_of_hamn_makes_no_image_hamns() {
    let bench = Bench::new("a-image-label").await;
    let engine = bench.context("web").engines.engine(&Place::Unix("/run/docker.sock".into())).unwrap();
    let id = bench.engine.image("app", FakeImage { labels: label_of_a_build(), ..Default::default() });
    applied(&bench, &file("")).await.unwrap();
    engine.untag("app:latest").await.unwrap();
    assert_eq!(deleted(&bench, false).await.unwrap(), json!({"deleted": true}));
    assert!(engine.image(&id).await.unwrap().is_some() && bench.engine.snapshot().tags.is_empty());
}
fn label_of_a_build() -> std::collections::BTreeMap<String, String> {
    [("dev.hamn.build".to_owned(), "1".to_owned())].into()
}

/// In place of the Docker CLI. A build gives `made` of the registry its tag and no
/// other name; like a real one it has the same ID each time.
#[cfg(unix)]
const BUILDS: &str = r#"#!/bin/bash
[ "$2" = version ] && exit 0
while [ "$1" != --tag ]; do shift; done
tag=$2
ask() {
    exec 3<>"/dev/tcp/127.0.0.1/${DOCKER_HOST##*:}"
    printf '%s /v1.44/images/%s HTTP/1.1\r\nHost: d\r\nContent-Length: 0\r\nConnection: close\r\n\r\n' "$1" "$2" >&3
    cat <&3 >/dev/null
}
ask POST 'create?fromImage=made&tag=latest'
ask POST "made/tag?repo=${tag%:*}&tag=${tag##*:}"
ask DELETE made:latest
"#;

/// What a headless command reports as an event goes to standard output, which then
/// is not one JSON document as on macOS.
#[cfg(unix)]
#[tokio::test]
async fn a_headless_build_reports_no_event() {
    for (label, end, is_built) in [("a-headless", "", true), ("a-headless-no", "exit 1\n", false)] {
        let bench = Bench::new(label).await;
        bench.engine.registry("made", FakeImage { labels: label_of_a_build(), ..Default::default() });
        let folder = std::fs::canonicalize(bench.store.root.parent().unwrap()).unwrap();
        std::fs::create_dir_all(folder.join("src")).unwrap();
        std::fs::write(folder.join("src/Dockerfile"), "FROM scratch\n").unwrap();
        let builds = BUILDS.replacen("exit 0\n", &format!("exit 0\necho '#1 a line of the build'\n{end}"), 1);
        std::fs::write(folder.join("docker"), builds).unwrap();
        std::fs::set_permissions(folder.join("docker"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        std::fs::write(folder.join("web.yaml"), file("").replace("reference: app", "build: {context: src}")).unwrap();
        let mut context = bench.context("web");
        context.engines.program = folder.join("docker").into();
        for headless in [true, false] {
            let request = crate::model::Request {
                words: vec!["vm".into(), "apply".into()],
                file: Some(folder.join("web.yaml").to_str().unwrap().into()),
                profile: Some("web".into()),
                yes: true,
                timeout: 600,
                headless,
                ..Default::default()
            };
            let (events, mut told) = tokio::sync::mpsc::channel(100);
            let cancel = CancellationToken::new();
            let answer =
                commands::answer(bench.store.clone(), &context.engines, &bench.openers, &request, &cancel, Some(events));
            let answer = Box::pin(answer).await;
            assert_eq!(answer.is_ok(), is_built, "{answer:?}");
            let mut lines = Vec::new();
            while let Some(event) = told.recv().await {
                lines.push(event.to_string());
            }
            // The TUI shows them.
            assert_eq!(lines.is_empty(), headless, "{lines:?}");
        }
    }
}

/// Requirement 12.13: a build can print a value that only the stored definition has,
/// and its lines are shown while it runs.
#[cfg(unix)]
#[tokio::test]
async fn the_progress_of_a_build_hides_a_stored_secret() {
    let bench = Bench::new("a-progress").await;
    bench.engine.registry("made", FakeImage { labels: label_of_a_build(), ..Default::default() });
    let folder = std::fs::canonicalize(bench.store.root.parent().unwrap()).unwrap();
    std::fs::create_dir_all(folder.join("src")).unwrap();
    std::fs::write(folder.join("src/Dockerfile"), "FROM scratch\n").unwrap();
    let builds = BUILDS.replacen("exit 0\n", "exit 0\necho '#1 it says hunter2' >&2\n", 1);
    std::fs::write(folder.join("docker"), builds).unwrap();
    std::fs::set_permissions(folder.join("docker"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    applied(&bench, &file("")).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let text = service.config().unwrap().unwrap().replace("cpus: 1", "cpus: 1\nsecretEnv: [HAMN_TEST_IS_NOT_SET]");
    service.set_config(&text.replace("  rootDisk", "  secrets: {HAMN_TEST_IS_NOT_SET: hunter2}\n  rootDisk")).unwrap();
    let mut context = bench.context("web");
    context.engines.program = folder.join("docker").into();
    let text = file("  secretEnv: [HAMN_TEST_IS_NOT_SET]\n").replace("reference: app", "build: {context: src}");
    let request = Request { folder: folder.clone(), ..request(&text) };
    let (events, mut told) = tokio::sync::mpsc::channel(100);
    apply(&context, &bench.openers, request, &CancellationToken::new(), Some(&events)).await.unwrap();
    drop(events);
    let mut lines = String::new();
    while let Some(event) = told.recv().await {
        lines += &event.to_string();
    }
    assert!(lines.contains("it says [redacted]") && !lines.contains("hunter2"), "{lines}");
}

/// Requirement 12.17. An image that Hamn built goes with the service. One that was
/// there before the build is the user's, though it is the same image: Docker knows
/// them by their contents, and the label is inherited.
#[cfg(unix)]
#[tokio::test]
async fn a_built_image_goes_unless_somebody_had_it() {
    for (way, goes) in [
        ("built", true), ("again", true), ("fails", true), ("theirs", false), ("theirs fails", false),
        ("pruned", false), ("by id", false), ("killed by id", false), ("held", true), ("held by id", false),
    ] {
        let bench = Bench::new(&format!("a-built-{}", way.replace(' ', "-"))).await;
        bench.engine.registry("made", FakeImage { labels: label_of_a_build(), ..Default::default() });
        let folder = std::fs::canonicalize(bench.store.root.parent().unwrap()).unwrap();
        std::fs::create_dir_all(folder.join("src")).unwrap();
        std::fs::write(folder.join("src/Dockerfile"), "FROM scratch\n").unwrap();
        std::fs::write(folder.join("docker"), BUILDS).unwrap();
        std::fs::set_permissions(folder.join("docker"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let mut context = bench.context("web");
        context.engines.program = folder.join("docker").into();
        let build = async || {
            let text = file("").replace("reference: app", "build: {context: src}");
            let request = Request { folder: folder.clone(), ..request(&text) };
            apply(&context, &bench.openers, request, &CancellationToken::new(), None).await
        };
        let engine = context.engines.engine(&Place::Unix("/run/docker.sock".into())).unwrap();
        // `docker build` of the same files without a name.
        let theirs = async || {
            bench.engine.image("made", FakeImage { labels: label_of_a_build(), ..Default::default() });
            engine.displace("made:latest").await.unwrap();
            engine.untag("made:latest").await.unwrap();
        };
        if way.starts_with("theirs") {
            theirs().await;
        }
        if way.ends_with("fails") {
            bench.engine.fail(&creates(&bench), 1, When::Before, How::Status(500, "no space left"));
            let failure = build().await.unwrap_err();
            says(&failure.message, &["no space left"]);
        } else {
            build().await.unwrap_or_else(|failure| panic!("{way}: {}", failure.message));
        }
        let made = bench.engine.made();
        match way {
            "again" => assert_eq!(build().await.unwrap()["action"], "none"),
            // The engine refuses to take the last name while a container needs the image.
            "held" | "held by id" => {
                let body = serde_json::from_value(json!({"Image": made})).unwrap();
                let theirs = engine.create("theirs", body).await.unwrap().0;
                applied(&bench, &file("")).await.unwrap();
                engine.remove(&theirs).await.unwrap();
            }
            // Killed before the definition was written, when only the tag names it.
            "killed by id" => std::fs::remove_file(context.service().dir().join("config.yaml")).unwrap(),
            "pruned" => {
                engine.remove(&containers(&bench)[0]).await.unwrap();
                let tag = context.service().names().image_tag(&made).unwrap();
                engine.untag(&tag).await.unwrap();
                assert!(engine.image(&made).await.unwrap().is_none());
                theirs().await;
                build().await.unwrap();
            }
            _ => {}
        }
        if way.ends_with("by id") {
            let text = file("").replace("reference: app", &format!("reference: \"{made}\""));
            applied(&bench, &text).await.unwrap_or_else(|failure| panic!("{way}: {}", failure.message));
        }
        if !way.ends_with("fails") {
            assert_eq!(deleted(&bench, false).await.unwrap(), json!({"deleted": true}), "{way}");
        }
        assert_eq!(engine.image(&made).await.unwrap().is_none(), goes, "{way}");
        let mut tags = bench.engine.snapshot().tags;
        // A first registration that failed leaves the helper.
        tags.retain(|tag| !tag.contains("helper"));
        assert_eq!(tags, ["app:latest"], "{way}");
    }
}

/// The temporary tag says no more what the build has made, once somebody has moved it.
#[cfg(unix)]
#[tokio::test]
async fn an_image_that_got_the_temporary_tag_of_a_build_stays() {
    let bench = Bench::new("a-moved-tag").await;
    bench.engine.registry("made", FakeImage { labels: label_of_a_build(), ..Default::default() });
    let folder = std::fs::canonicalize(bench.store.root.parent().unwrap()).unwrap();
    std::fs::create_dir_all(folder.join("src")).unwrap();
    std::fs::write(folder.join("src/Dockerfile"), "FROM scratch\n").unwrap();
    std::fs::write(folder.join("docker"), BUILDS).unwrap();
    std::fs::set_permissions(folder.join("docker"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let mut context = bench.context("web");
    context.engines.program = folder.join("docker").into();
    let engine = context.engines.engine(&Place::Unix("/run/docker.sock".into())).unwrap();
    let theirs = bench.engine.image("theirs", FakeImage::default());
    let request = Request { folder, ..request(&file("").replace("reference: app", "build: {context: src}")) };
    let create = creates(&bench);
    bench.engine.fail(&create, 1, When::Before, How::Hold);
    let never = CancellationToken::new();
    let (answer, ()) = tokio::join!(apply(&context, &bench.openers, request, &never, None), async {
        let is_asked = async || bench.engine.requests().iter().any(|text| text.starts_with(&create));
        until("the container is asked for", is_asked).await;
        let tags = bench.engine.snapshot().tags;
        let temporary = tags.iter().find(|tag| tag.starts_with("hamn.invalid/build:")).unwrap();
        engine.tag(&theirs, temporary).await.unwrap();
        engine.untag("theirs:latest").await.unwrap();
        bench.engine.release();
    });
    answer.unwrap();
    assert!(engine.image(&theirs).await.unwrap().is_some());
    assert!(!bench.engine.snapshot().tags.iter().any(|tag| tag.starts_with("hamn.invalid/")));
}

/// When a tag cannot be given to another image it stays, and is told.
#[tokio::test]
async fn a_tag_that_cannot_be_moved_stays() {
    let bench = Bench::new("a-image-stays").await;
    let engine = bench.context("web").engines.engine(&Place::Unix("/run/docker.sock".into())).unwrap();
    applied(&bench, &file("")).await.unwrap();
    engine.untag("app:latest").await.unwrap();
    bench.engine.fail("POST /images/create", 1, When::Before, How::Status(500, "no space left"));
    let answer = deleted(&bench, false).await.unwrap();
    says(&warnings(&answer), &["the tag hamn-service/", "stays", "no space left"]);
    assert!(engine.image(&bench.app).await.unwrap().is_some());
}

/// Requirement 13.13: a container of the user can keep a volume without a name
/// that belonged to the container of the service.
#[tokio::test]
async fn a_volume_that_a_container_of_the_user_has_stops_nothing() {
    for way in ["reset", "delete", "purge", "change"] {
        let bench = Bench::new(&format!("a-theirs-{way}")).await;
        bench.engine.image("app", FakeImage { volumes: vec!["/cache".into()], ..Default::default() });
        applied(&bench, &file(DATA)).await.unwrap();
        let service = bench.store.service("web").unwrap();
        let made = || service.holdings().unwrap().map(|holdings| holdings.containers).unwrap_or_default();
        let nameless = made().into_values().next().unwrap().anonymous_volumes.remove(0);
        let mount = json!({"Image": "app:latest", "HostConfig": {"Mounts": [{"Type": "volume", "Source": nameless, "Target": "/x"}]}});
        let body: ContainerCreateBody = serde_json::from_value(mount).unwrap();
        bench.docker("web").await.create("theirs", body).await.unwrap();
        let answer = match way {
            "reset" => reset(&bench).await,
            "change" => applied(&bench, &file(&format!("{DATA}  env: {{A: b}}\n"))).await,
            _ => deleted(&bench, way == "purge").await,
        };
        let answer = answer.unwrap_or_else(|failure| panic!("{way}: {}", failure.message));
        says(&format!("{way}: {}", warnings(&answer)), &[&nameless, "is used by another container"]);
        let left = bench.engine.snapshot();
        assert!(left.volumes.contains_key(&nameless) && left.containers.contains_key("theirs"), "{way}");
        assert!(made().values().all(|made| !made.anonymous_volumes.contains(&nameless)), "{way}");
        // It is the user's now, and nothing tells it a second time.
        let answer = applied(&bench, &file(DATA)).await.unwrap();
        assert!(!warnings(&answer).contains(&nameless), "{way}: {answer}");
    }
}

/// Requirement 1.7: also when a definition without data came between.
#[tokio::test]
async fn size_of_a_left_volume() {
    let bench = with_data("a-size").await;
    let two = file(DATA).replace("sizeGiB: 1", "sizeGiB: 2");
    let refused = async || {
        for answer in [applied(&bench, &two).await, looked(&bench, &two).await] {
            let failure = answer.unwrap_err();
            assert_eq!(failure.code, "conflict", "{}", failure.message);
            says(&failure.message, &["from 1 to 2", "vm delete --purge"]);
        }
    };
    refused().await;
    let answer = applied(&bench, &file("")).await.unwrap();
    says(&warnings(&answer), &["stays and is not used", &volume(&bench)]);
    refused().await;
    deleted(&bench, false).await.unwrap();
    refused().await;
    let answer = applied(&bench, &file(DATA)).await.unwrap();
    says(&warnings(&answer), &["was kept by vm delete, and its contents are used again"]);
    assert_eq!(data(&bench.engine, &bench).unwrap().len(), 1);
    // A first registration that failed has settled nothing.
    let bench = Bench::new("a-unsettled").await;
    bench.engine.fail(&creates(&bench), 1, When::Before, How::Status(500, "no"));
    let failure = applied(&bench, &file(DATA)).await.unwrap_err();
    says(&failure.message, &["the data volume", &volume(&bench), "stays in"]);
    applied(&bench, &two).await.unwrap();
    assert_eq!(bench.store.service("web").unwrap().holdings().unwrap().unwrap().volume.unwrap().size_gib, 2);
}

/// Requirement 13.10.
#[tokio::test]
async fn clears_lost() {
    let bench = Bench::new("a-lost").await;
    applied(&bench, &file("")).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let lost = || service.holdings().unwrap().unwrap().root_disk_lost_ms;
    let prune = async || {
        let engine = bench.docker("web").await;
        engine.remove(&containers(&bench)[0]).await.unwrap();
    };
    prune().await;
    bench.start("web").await.unwrap();
    bench.stop("web").await.unwrap();
    assert!(lost().is_some());
    applied(&bench, &file("")).await.unwrap();
    assert!(lost().is_none());
    // One that this very start finds is said, and stays in `vm status`.
    prune().await;
    let answer = started(&bench, &file("")).await.unwrap();
    says(&warnings(&answer), &["was gone and was made again"]);
    assert!(lost().is_some());
}

/// The failure of a `vm apply`, and `meanwhile` while it looks for its image.
async fn while_it_looks(bench: &Bench, change: &str, meanwhile: &dyn Fn()) -> Failure {
    bench.engine.fail("GET /images/app/json", 1, When::Before, How::Hold);
    let asked = bench.engine.requests().len();
    let (answer, ()) = tokio::join!(applied(bench, change), async {
        let looks = async || bench.engine.requests()[asked..].iter().any(|text| text.starts_with("GET /images/app/json"));
        until("it looks for the image", looks).await;
        meanwhile();
        bench.engine.release();
    });
    answer.expect_err("it was applied")
}
/// Another registration and another `vm delete` came between: config.yaml can be the
/// same then, and the record tells of another volume or another engine.
#[tokio::test]
async fn the_record_is_checked_again_under_the_lock() {
    let bench = with_data("a-recheck").await;
    deleted(&bench, false).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let volume_of = |size: u32| {
        service.update_holdings(|holdings| holdings.volume.as_mut().unwrap().size_gib = size).unwrap();
    };
    let failure = while_it_looks(&bench, &file(DATA), &|| volume_of(2)).await;
    says(&failure.message, &["from 2 to 1", "vm delete --purge"]);
    assert_eq!(service.holdings().unwrap().unwrap().volume.unwrap().size_gib, 2);
    volume_of(1);
    let failure = while_it_looks(&bench, &file(DATA), &|| {
        service.update_holdings(|holdings| holdings.engine_id = "another".into()).unwrap();
    })
    .await;
    says(&failure.message, &["changed by another command", "nothing was written"]);
    assert_eq!((failure.code.as_str(), containers(&bench).len()), ("conflict", 0));
}

/// Two reads of config.yaml can have another command between them.
#[tokio::test]
async fn a_definition_and_its_version_are_of_the_same_bytes() {
    let bench = Bench::new("a-read").await;
    applied(&bench, &file("")).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let one = service.config().unwrap().unwrap();
    let texts = [one.clone(), one.replace("memoryMiB: 128", "memoryMiB: 129")];
    let versions: Vec<_> = texts.iter().map(|text| {
        service.set_config(text).unwrap();
        service.version().unwrap()
    }).collect();
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| (0..400).for_each(|turn| service.set_config(&texts[turn % 2]).unwrap()));
        while !writer.is_finished() {
            let present = Present::read(service).unwrap();
            let memory = present.definition.unwrap().number(field("memoryMiB")).unwrap();
            assert_eq!(present.version, versions[usize::from(memory == 129)], "it is of {memory} MiB");
        }
    });
}

/// Requirement 12.8: what another command does while an image is looked for.
#[tokio::test]
async fn changed_meanwhile() {
    let bench = Bench::new("a-between").await;
    applied(&bench, &file("")).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let there = containers(&bench);
    let while_it_looks = async |change: &str, meanwhile: &dyn Fn()| while_it_looks(&bench, &file(change), meanwhile).await;
    let other = service.config().unwrap().unwrap().replace("memoryMiB: 128", "memoryMiB: 129");
    assert_ne!(Some(&other), service.config().unwrap().as_ref());
    let failure = while_it_looks("  env: {A: b}\n", &|| service.set_config(&other).unwrap()).await;
    assert_eq!(failure.code, "conflict");
    says(&failure.message, &["changed by another command", "nothing was written"]);
    assert_eq!((service.config().unwrap(), containers(&bench)), (Some(other), there.clone()));
    let failure = while_it_looks("  env: {A: b}\n", &|| service.set_deleted(true).unwrap()).await;
    assert_eq!(failure.code, "conflict");
    assert_eq!(containers(&bench), there);
}

/// Requirements 1.3 and 11.1, first without the lock and then under it.
#[tokio::test]
async fn set_is_checked_twice() {
    let bench = Bench::new("a-set").await;
    let taken = bench.register("db", &bench.app, "").await;
    let same = open_file(taken, "");
    let failure = applied(&bench, &same).await.unwrap_err();
    says(&failure.message, &["db"]);
    assert!(!bench.engine.requests().iter().any(|text| text.starts_with("GET /images/app/json")));
    let db = bench.store.service("db").unwrap();
    let config = db.config().unwrap().unwrap();
    std::fs::remove_file(db.dir().join("config.yaml")).unwrap();
    bench.engine.fail("GET /images/app/json", 1, When::Before, How::Hold);
    let (answer, ()) = tokio::join!(applied(&bench, &same), async {
        let looks = async || bench.engine.requests().iter().any(|text| text.starts_with("GET /images/app/json"));
        until("it looks for the image", looks).await;
        db.set_config(&config).unwrap();
        bench.engine.release();
    });
    assert_eq!(answer.unwrap_err().message, failure.message);
    assert!(containers(&bench).is_empty() && !bench.store.service("web").unwrap().dir().exists());
}

/// Requirement 11.9, with the text of macOS.
#[tokio::test]
async fn delete_of_a_target() {
    let bench = Bench::new("a-target").await;
    applied(&bench, &file(DATA)).await.unwrap();
    bench.add("shop", &bench.app, "connects: [web]").await;
    let there = bench.engine.snapshot();
    for answer in [deleted(&bench, false).await, deleted(&bench, true).await, forgotten(&bench).await] {
        let failure = answer.unwrap_err();
        assert_eq!(failure.code, "conflict");
        assert_eq!(
            failure.message,
            "service web cannot be deleted: these services connect to it: shop; delete them, or take it out of their connects, first"
        );
    }
    assert_eq!(bench.engine.snapshot(), there);
    assert!(bench.store.service("web").unwrap().is_registered().unwrap());
}

/// Requirement 12.14: a value of `config.yaml` is kept when this environment has
/// none.
#[tokio::test]
async fn secret_is_kept_or_named() {
    let bench = Bench::new("a-secret").await;
    let secrets = "secretEnv: [HAMN_TEST_IS_NOT_SET]";
    let missing = applied(&bench, &file(&format!("  {secrets}\n"))).await.unwrap_err();
    assert_eq!(missing.code, "invalidRequest");
    says(&missing.message, &["HAMN_TEST_IS_NOT_SET"]);
    let mut stored = Definition::parse(Host::Posix, file(&format!("  {secrets}\n")).as_bytes()).unwrap();
    stored.set_secret("HAMN_TEST_IS_NOT_SET", "kept-value").unwrap();
    stored.set(field("stored.imageId"), &bench.app).unwrap();
    stored.set(field("stored.rootDisk"), "root-7.img").unwrap();
    applied(&bench, &file("")).await.unwrap();
    let service = bench.store.service("web").unwrap();
    service.set_config(&replace::text(&stored).unwrap()).unwrap();
    let answer = applied(&bench, &file(&format!("  {secrets}\n  env: {{A: b}}\n"))).await.unwrap();
    assert!(!answer.to_string().contains("kept-value"), "{answer}");
    says(&warnings(&answer), &["docker inspect"]);
    let env = json!(["A=b", "HAMN_TEST_IS_NOT_SET=kept-value"]);
    assert!(bench.engine.create_bodies().iter().any(|body| body["Env"] == env));
    // Requirement 12.13: nor when the engine repeats it in a failure.
    bench.engine.fail(&creates(&bench), 1, When::Before, How::Status(500, "no kept-value here"));
    let failure = applied(&bench, &file(&format!("  {secrets}\n  env: {{A: c}}\n"))).await.unwrap_err();
    says(&failure.message, &["no [redacted] here"]);
    // Nor when the new definition has it no more: the old container has it.
    let name = containers(&bench).into_iter().find(|name| name.contains(".service.")).unwrap();
    let engine = bench.docker("web").await;
    let id = engine.container(&name).await.unwrap().unwrap().id;
    bench.engine.fail(&format!("DELETE /containers/{id}"), 1, When::Before, How::Status(409, "no kept-value here"));
    let answer = applied(&bench, &file("  env: {A: c}\n")).await;
    let told = answer.map_or_else(|failure| failure.message, |answer| answer.to_string());
    assert!(!told.contains("kept-value"), "{told}");
}

/// Requirement 12.13: the version before is back, and its definition does not have the
/// secret of the one whose container the engine does not remove.
#[test]
fn a_version_that_failed_shows_no_secret_on_standard_error() {
    use crate::query_process::{hold_reports, release_reports, reports_test_lock};
    let _serial = reports_test_lock();
    let home = std::env::var("HOME").unwrap();
    let says: &'static str = Box::leak(format!("canary KEY={home} here").into_boxed_str());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let is_back = runtime.block_on(async {
        let bench = Bench::within("a-back-secret", HURRY).await;
        let address = free_address();
        started(&bench, &open_file(address, "")).await.unwrap();
        let before = containers(&bench);
        bench.engine.app(App { ready_after: None, ..App::default() });
        let create = creates(&bench);
        bench.engine.fail(&create, 1, When::Before, How::Hold);
        hold_reports();
        let change = open_file(address, "  secretEnv: [HOME]\n");
        let (answer, ()) = tokio::join!(started(&bench, &change), async {
            let asked = bench.engine.requests().len();
            let is_asked = async || bench.engine.requests()[asked..].iter().any(|text| text.starts_with(&create));
            until("the container is asked for", is_asked).await;
            bench.engine.release();
            let made = async || containers(&bench).into_iter().find(|name| name.contains(".service.") && !before.contains(name));
            until("the container is there", async || made().await.is_some()).await;
            let id = bench.docker("web").await.container(&made().await.unwrap()).await.unwrap().unwrap().id;
            // For the replacement and for the registration around it.
            for nth in 1..=2 {
                bench.engine.fail(&format!("DELETE /containers/{id}"), nth, When::Before, How::Status(500, says));
            }
        });
        answer.is_err_and(|failure| !failure.message.contains(&home))
    });
    let told: Vec<_> = release_reports().into_iter().filter(|text| text.contains("canary")).collect();
    assert!(is_back && told.len() == 2 && told.iter().all(|text| text.contains("KEY=[redacted] here")), "{told:?}");
}

/// Requirements 6.7 and 12.18.
#[tokio::test]
async fn says_what_inspect_shows() {
    let bench = Bench::new("a-inspect").await;
    let image = FakeImage { volumes: vec!["/data/sub".into(), "/var/cache".into()], ..Default::default() };
    bench.engine.image("app", image);
    bench.add("db", &bench.app, "").await;
    let answer = applied(&bench, &file(&format!("{DATA}  env: {{A: b}}\n  connects: [db]\n"))).await.unwrap();
    let told = warnings(&answer);
    says(&told, &["docker inspect", "169.254.169.254", "/var/cache (VOLUME)", "is new; data.sizeGiB is fixed until vm delete --purge"]);
    says(&told, &["/data/sub (VOLUME)"]);
    // Whatever the change is, and before it is made.
    let env = "  env: {A: b}\n";
    let bench = Bench::new("a-inspect-all").await;
    for (text, action) in [
        (file(env), "create"),
        (file(env), "none"),
        (file(env).replace("memoryMiB: 128", "memoryMiB: 256"), "configure"),
        (file("  env: {A: c}\n"), "configure"),
    ] {
        for answer in [looked(&bench, &text).await, applied(&bench, &text).await] {
            let answer = answer.unwrap();
            assert_eq!(answer["action"], action);
            assert_eq!(warnings(&answer).matches("docker inspect").count(), 1, "{answer}");
        }
    }
    let plain = Bench::new("a-plain").await;
    assert!(!warnings(&looked(&plain, &file("")).await.unwrap()).contains("docker inspect"));
    let told = warnings(&applied(&plain, &file("")).await.unwrap());
    assert!(["docker inspect", "169.254", "VOLUME", "volume"].iter().all(|part| !told.contains(part)), "{told}");
}

/// Requirement 16.5.
#[tokio::test]
async fn reachable_loopback() {
    for (label, third, says_rootless, reached) in [
        ("a-loop", 2, false, true),
        ("a-noloop", 2, false, false),
        // RootlessKit was given another network.
        ("a-loop-cidr", 3, true, true),
        ("a-noloop-cidr", 3, true, false),
    ] {
        let bench = Bench::new(label).await;
        bench.engine.rootless_in(std::net::Ipv4Addr::new(10, 0, third, 0), reached);
        if says_rootless {
            bench.engine.info("SecurityOptions", json!(["name=rootless"]));
        }
        let told = warnings(&applied(&bench, &file("")).await.unwrap());
        assert_eq!(told.contains("reach programs that listen on 127.0.0.1"), reached, "{label}: {told}");
        assert_eq!(told.contains("connects in its definition does not prevent that"), reached, "{label}: {told}");
        assert_eq!(bench.busy(), Vec::<String>::new());
    }
}

/// Requirement 13.23: the address is closed, and all that is there stays.
#[tokio::test]
async fn unreached_removes_nothing() {
    let bench = Bench::new("a-off").await;
    let address = free_address();
    started(&bench, &open_file(address, DATA)).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let (there, config) = (bench.engine.snapshot(), service.config().unwrap());
    let holdings = || serde_json::to_value(service.holdings().unwrap().unwrap()).unwrap();
    for operation in ["reset", "delete", "purge"] {
        bench.engine.off(false);
        let answer = match operation {
            "reset" => reset(&bench).await,
            _ => deleted(&bench, operation == "purge").await,
        };
        let failure = answer.unwrap_err();
        assert_eq!(failure.code, "dockerUnreachable", "{operation}: {}", failure.message);
        says(&failure.message, &["its address is closed, and nothing confirms that its container has ended"]);
        assert_eq!(failure.message.contains("vm delete --forget"), operation != "reset");
        assert!(client(address).await.is_err() && service.is_registered().unwrap(), "{operation}");
        bench.engine.on();
        let now = bench.engine.snapshot();
        assert_eq!((now.volumes, now.networks, now.tags), (there.volumes.clone(), there.networks.clone(), there.tags.clone()));
        let own = |all: std::collections::BTreeMap<String, (bool, Vec<String>)>| {
            all.into_iter().find(|(name, _)| name.contains(".service.")).unwrap()
        };
        assert_eq!(own(now.containers), own(there.containers.clone()), "{operation}");
        assert_eq!(service.config().unwrap(), config);
        assert!(holdings()["volume"].is_object());
    }
    deleted(&bench, false).await.unwrap();
    assert_eq!(data(&bench.engine, &bench), there.volumes.get(&volume(&bench)).cloned());
}

/// Requirement 13.14: it goes on running.
/// Requirement 13.23, at every look at the engine.
#[tokio::test]
async fn a_delete_that_loses_the_engine_leaves_the_service() {
    let bench = Bench::new("a-lost").await;
    applied(&bench, &file(DATA)).await.unwrap();
    for nth in 1.. {
        // Each look has its own.
        bench.engine.fail("GET /info", nth, When::Before, How::Status(500, "server error"));
        let Err(failure) = deleted(&bench, false).await else {
            assert!(nth > 2, "it looks before and after the container has ended");
            break;
        };
        says(&failure.message, &["server error", "nothing was removed", "vm delete --forget --profile web"]);
        assert!(bench.store.service("web").unwrap().is_registered().unwrap(), "look {nth}");
    }
}
#[tokio::test]
async fn reset_needs_the_image() {
    let bench = Bench::new("a-noimage").await;
    let address = free_address();
    started(&bench, &open_file(address, DATA)).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let (there, config) = (bench.container("web"), service.config().unwrap());
    let look = format!("GET /images/{}/json", bench.app);
    bench.engine.fail(&look, 1, When::Before, How::Status(404, "No such image"));
    let failure = reset(&bench).await.unwrap_err();
    assert_eq!(failure.code, "operationFailed");
    says(&failure.message, &["is gone", "the present one stays"]);
    client(address).await.unwrap();
    assert_eq!((bench.container("web"), service.config().unwrap()), (there, config));
    // Nor with a volume that is not its own.
    let engine = bench.docker("web").await;
    bench.stop("web").await.unwrap();
    let container = containers(&bench);
    engine.remove(&container[0]).await.unwrap();
    engine.remove_volume(&volume(&bench)).await.unwrap();
    let failure = reset(&bench).await.unwrap_err();
    says(&failure.message, &["the data volume of service web is gone"]);
    assert!(data(&bench.engine, &bench).is_none());
}

/// Requirement 13.14: another container, the same volume, stopped.
#[tokio::test]
async fn a_reset_gives_up_the_container_and_keeps_the_data() {
    let bench = Bench::new("a-reset").await;
    let address = free_address();
    started(&bench, &open_file(address, DATA)).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let (there, version) = (bench.engine.snapshot(), service.version().unwrap());
    let row = reset(&bench).await.unwrap();
    assert_eq!((&row["state"], &row["lastOperation"]["operation"]), (&json!("stopped"), &json!("vm reset")));
    assert_eq!(row["lastOperation"]["status"], "completed");
    assert_eq!((bench.container("web"), bench.busy()), ((false, Vec::new()), Vec::new()));
    assert_ne!(service.version().unwrap(), version);
    let now = bench.engine.snapshot();
    assert_eq!((now.volumes, now.networks, now.tags), (there.volumes, there.networks, there.tags));
    assert_eq!(now.containers.len(), 1);
    assert!(client(address).await.is_err());
    bench.start("web").await.unwrap();
    client(address).await.unwrap();
    assert_eq!((bench.container("web").1.len(), data(&bench.engine, &bench).unwrap().len()), (1, 2));

    // The old contents are given up before the new container is there.
    bench.engine.fail(&creates(&bench), 1, When::Before, How::Status(500, "no space left"));
    let failure = reset(&bench).await.unwrap_err();
    says(&failure.message, &["no space left", "the contents outside the data volume are given up"]);
    assert_eq!(service.operation().status, "failed");
    bench.start("web").await.unwrap();
    client(address).await.unwrap();
    assert_eq!((bench.container("web").1.len(), data(&bench.engine, &bench).unwrap().len()), (1, 3));
}

/// Requirement 13.13. `--purge` afterwards takes the volume and the folder, also
/// when the last definition had no data.
#[tokio::test]
async fn a_delete_keeps_the_volume_and_a_purge_takes_it() {
    for (label, last) in [("a-delete", DATA), ("a-deldata", "")] {
        let bench = with_data(label).await;
        applied(&bench, &file(last)).await.unwrap();
        let service = bench.store.service("web").unwrap();
        let before = data(&bench.engine, &bench);
        assert_eq!(deleted(&bench, false).await.unwrap(), json!({"deleted": true}));
        let left = bench.engine.snapshot();
        assert_eq!((left.containers.len(), left.networks.len(), left.volumes.len()), (0, 0, 1));
        assert_eq!((left.tags, before), (vec!["app:latest".to_owned()], data(&bench.engine, &bench)));
        assert!(!service.is_registered().unwrap() && service.dir().join("config.yaml").exists());
        deleted(&bench, false).await.unwrap();
        assert_eq!(bench.engine.snapshot().volumes.len(), 1);
        let answer = deleted(&bench, true).await.unwrap();
        assert_eq!(answer, json!({"deleted": true, "purged": true, "alreadyAbsent": false}));
        assert!(bench.engine.snapshot().volumes.is_empty() && !service.dir().exists());
    }
}

/// Requirement 5.5. Another home may be between a look at the image and the start
/// of its first helper, and has nothing else in the engine then.
#[tokio::test]
async fn the_last_delete_leaves_the_helper_image_of_another_home() {
    let (bench, other) = Bench::two_homes("a-helper").await;
    let helpers = || bench.engine.snapshot().tags.into_iter().filter(|tag| tag.contains("helper")).count();
    applied(&bench, &file("")).await.unwrap();
    other.register("web", &other.app, "").await;
    let context = other.context("web");
    let site = wake::site(&context).await.unwrap();
    assert!(bench.engine.snapshot().containers.len() == 1, "only the service of the first home");
    deleted(&bench, false).await.unwrap();
    assert_eq!(helpers(), 1);
    let body = ContainerCreateBody { image: Some(site.helper), ..Default::default() };
    let (id, _) = site.engine.create("theirs", body).await.unwrap();
    site.engine.remove(&id).await.unwrap();
    commands::delete(&context, &other.openers, false, &CancellationToken::new()).await.unwrap();
    assert_eq!(helpers(), 0);
}

/// Requirement 13.16: an empty volume in place of a lost one only after a
/// `vm delete`, and the answer says it.
#[tokio::test]
async fn lost_data_are_told_and_not_replaced() {
    let bench = with_data("a-gone").await;
    let engine = bench.docker("web").await;
    engine.remove(&containers(&bench)[0]).await.unwrap();
    engine.remove_volume(&volume(&bench)).await.unwrap();
    let change = file(&format!("{DATA}  env: {{A: b}}\n"));
    for answer in [applied(&bench, &change).await, started(&bench, &change).await, started(&bench, &file(DATA)).await] {
        says(&answer.unwrap_err().message, &["the data volume of service web is gone", "use vm delete and then vm apply"]);
        assert_eq!(data(&bench.engine, &bench), None);
    }
    deleted(&bench, false).await.unwrap();
    let answer = applied(&bench, &change).await.unwrap();
    says(&warnings(&answer), &["nothing was left of the data of service web", &volume(&bench)]);
}

/// Only `docker volume rm` by the user takes what Hamn did not record.
#[tokio::test]
async fn a_purge_leaves_a_volume_that_it_does_not_know() {
    let bench = with_data("a-unknown").await;
    let service = bench.store.service("web").unwrap();
    let there = data(&bench.engine, &bench);
    service.update_holdings(|holdings| holdings.volume.as_mut().unwrap().value = "another".into()).unwrap();
    for _ in 0..2 {
        let failure = deleted(&bench, true).await.unwrap_err();
        assert_eq!(failure.code, "conflict");
        says(&failure.message, &["docker volume rm", &volume(&bench)]);
        assert_eq!(data(&bench.engine, &bench), there);
        assert!(service.dir().join("service-engine.json").exists() && service.is_deleted().unwrap());
    }
    bench.docker("web").await.remove_volume(&volume(&bench)).await.unwrap();
    deleted(&bench, true).await.unwrap();
    assert!(!service.dir().exists());

    // One of the same name without our labels is nobody's data here.
    let bench = Bench::new("a-notours").await;
    applied(&bench, &file("")).await.unwrap();
    bench.docker("web").await.create_volume(&volume(&bench), Default::default()).await.unwrap();
    deleted(&bench, true).await.unwrap();
    assert!(data(&bench.engine, &bench).is_some());
    // A folder that is not one of a service.
    let dir = bench.store.service("web").unwrap().dir();
    crate::private_files::replace(&dir.join("notes"), b"mine").unwrap();
    assert_eq!(deleted(&bench, true).await.unwrap_err().code, "conflict");
    assert!(dir.join("notes").exists());
}

/// Requirement 13.28, with an engine that is gone and with records that cannot
/// be read.
#[tokio::test]
async fn forget_asks_no_engine_and_names_what_is_left() {
    for damaged in [false, true] {
        let bench = Bench::new(if damaged { "a-forgetbad" } else { "a-forget" }).await;
        let address = free_address();
        started(&bench, &open_file(address, DATA)).await.unwrap();
        let service = bench.store.service("web").unwrap();
        let there = bench.engine.snapshot();
        if damaged {
            std::fs::write(service.dir().join("service-engine.json"), "{").unwrap();
            std::fs::write(service.dir().join("config.yaml"), "{").unwrap();
        }
        bench.engine.off(false);
        let asked = bench.engine.requests().len();
        let answer = forgotten(&bench).await.unwrap();
        assert_eq!(answer["forgotten"], true);
        let left = &answer["mayBeLeft"];
        assert_eq!(left["volume"], json!(volume(&bench)));
        assert_eq!((left["engine"].is_null(), left["containers"].as_array().unwrap().is_empty()), (damaged, damaged));
        for name in left["containers"].as_array().unwrap() {
            assert!(there.containers.contains_key(name.as_str().unwrap()), "{name}");
        }
        assert!(there.networks.contains_key(left["network"].as_str().unwrap()));
        let filter = left["filter"].as_str().unwrap().strip_prefix("name=").unwrap().to_owned();
        assert!(there.containers.keys().chain(there.volumes.keys()).all(|name| name.contains(&filter)));
        says(&warnings(&answer), &["may still run", &filter]);
        assert!(!service.dir().exists() && client(address).await.is_err());
        let requests = bench.engine.requests();
        assert!(requests[asked..].iter().all(|text| !text.contains("/volumes") && !text.starts_with("DELETE /networks")), "{requests:?}");
        bench.engine.on();
        assert_eq!(bench.engine.snapshot().volumes, there.volumes);
        // A new registration ends the old container and has the data again.
        let answer = applied(&bench, &file(DATA)).await.unwrap();
        says(&warnings(&answer), &["its contents are used"]);
        assert_eq!((containers(&bench).len(), bench.engine.snapshot().volumes), (1, there.volumes));
    }
}

/// Requirement 13.17.
#[tokio::test]
async fn other_engine() {
    // With its container there.
    let second = FakeEngine::start().await;
    second.info("ID", "second".into());
    let bench = Bench::beside("a-other", &second).await;
    let app = second.image("app", FakeImage::default());
    bench.add_beside("web", &app, "data: {mountPoint: /data, sizeGiB: 1}").await;
    let service = bench.store.service("web").unwrap();
    let there = second.snapshot();
    for answer in [applied(&bench, &file(DATA)).await, looked(&bench, &file(DATA)).await, started(&bench, &file(DATA)).await] {
        let failure = answer.unwrap_err();
        assert_eq!(failure.code, "conflict");
        says(&failure.message, &["unix:///second/docker.sock", "its container or its data is there", "not moved"]);
    }
    assert_eq!(second.snapshot(), there);
    // Deleted there, with its data: a failure in the new engine forgets nothing.
    deleted(&bench, false).await.unwrap();
    let kept = second.snapshot().volumes;
    assert_eq!(kept.len(), 1);
    let old = serde_json::to_value(service.holdings().unwrap()).unwrap();
    bench.engine.fail(&creates(&bench), 1, When::Before, How::Status(500, "no"));
    let failure = applied(&bench, &file(DATA)).await.unwrap_err();
    says(&failure.message, &["the data volume", "stays in"]);
    assert_eq!(serde_json::to_value(service.holdings().unwrap()).unwrap(), old);
    assert!(service.is_deleted().unwrap() && containers(&bench).is_empty());
    let answer = applied(&bench, &file(DATA)).await.unwrap();
    says(&warnings(&answer), &["the data of service web was not moved", "unix:///second/docker.sock"]);
    assert!(!warnings(&answer).contains("nothing was left"), "{answer}");
    assert_eq!(second.snapshot().volumes, kept);
    assert_ne!(service.holdings().unwrap().unwrap().engine_id, "second");
    deleted(&bench, true).await.unwrap();
    assert_eq!((second.snapshot().volumes, bench.engine.snapshot().volumes.len()), (kept, 0));
}

/// The old engine is reached and has nothing of the service any more.
#[tokio::test]
async fn a_service_moves_from_an_engine_that_has_nothing_of_it() {
    let second = FakeEngine::start().await;
    second.info("ID", "second".into());
    let bench = Bench::beside("a-moves", &second).await;
    let app = second.image("app", FakeImage::default());
    bench.add_beside("web", &app, "data: {mountPoint: /data, sizeGiB: 1}").await;
    let service = bench.store.service("web").unwrap();
    for name in second.snapshot().containers.keys() {
        bench.docker("web").await.remove(name).await.unwrap();
    }
    assert_eq!(applied(&bench, &file(DATA)).await.unwrap_err().code, "conflict");
    bench.docker("web").await.remove_volume(&volume(&bench)).await.unwrap();
    let told = looked(&bench, &file(DATA)).await.unwrap();
    assert_eq!((&told["action"], &told["rootDisk"]), (&json!("configure"), &json!("replaced")));
    says(&warnings(&told), &["moves to another Docker Engine"]);
    // As it was when that fails.
    bench.engine.fail(&creates(&bench), 1, When::Before, How::Status(500, "no"));
    let config = service.config().unwrap();
    applied(&bench, &file(DATA)).await.unwrap_err();
    assert_eq!((service.holdings().unwrap().unwrap().engine_id.as_str(), service.config().unwrap()), ("second", config));
    let answer = started(&bench, &file(DATA)).await.unwrap();
    assert_eq!((&answer["action"], &answer["started"]), (&json!("configure"), &json!(true)));
    assert!(!warnings(&answer).contains("was not moved"), "{answer}");
    assert_ne!(service.holdings().unwrap().unwrap().engine_id, "second");
    assert!(bench.container("web").0 && second.snapshot().networks.is_empty());
}

/// Requirement 12.5: also when it was started while the image was looked for.
#[tokio::test]
async fn started_meanwhile() {
    let bench = Bench::new("a-meanwhile").await;
    let address = free_address();
    let (text, change) = (open_file(address, ""), open_file(address, "  env: {A: b}\n"));
    applied(&bench, &text).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let config = service.config().unwrap();
    bench.engine.fail("GET /images/app/json", 1, When::Before, How::Hold);
    let asked = bench.engine.requests().len();
    let (answer, ()) = tokio::join!(applied(&bench, &change), async {
        let looks = async || bench.engine.requests()[asked..].iter().any(|text| text.starts_with("GET /images/app/json"));
        until("it looks for the image", looks).await;
        bench.start("web").await.unwrap();
        bench.engine.release();
    });
    for answer in [answer, applied(&bench, &change).await] {
        let failure = answer.unwrap_err();
        assert_eq!(failure.code, "conflict");
        says(&failure.message, &["service web is not stopped", "vm apply --start"]);
        assert_eq!(service.config().unwrap(), config);
        client(address).await.unwrap();
    }
    assert_eq!(containers(&bench).iter().filter(|name| name.contains(".service.")).count(), 1);
    // And that is how it goes.
    let answer = started(&bench, &change).await.unwrap();
    assert_eq!((&answer["action"], &answer["started"]), (&json!("configure"), &json!(true)));
    says(&warnings(&answer), &["env changed"]);
    client(address).await.unwrap();
    assert_eq!(bench.container("web").1.len(), 1);
}

/// A `vm apply --start` of `change` that is held when it has made config.yaml
/// that of the new version, which has not answered, and another task meanwhile.
async fn while_replacing<T>(bench: &Bench, change: &str, meanwhile: impl Future<Output = T>) -> (Option<Result<Value>>, T) {
    let service = bench.store.service("web").unwrap();
    let before = service.config().unwrap();
    bench.engine.app(App { ready_after: None, ..App::default() });
    let mut change = Box::pin(started(bench, change));
    // It runs too: a container that begins after the next `app` would answer.
    let begun = until("the new version is registered and runs", async || {
        service.config().unwrap() != before && bench.container("web").0
    });
    tokio::select! {
        biased;
        () = begun => {}
        ended = &mut change => return (Some(ended), meanwhile.await),
    }
    bench.engine.app(App::default());
    // Not polled any more: as slow as it can be.
    let done = meanwhile.await;
    drop(change);
    (None, done)
}

/// Requirement 12.22: the second one does not wait for the first.
#[tokio::test]
async fn a_second_replacement_answers_at_once() {
    let bench = Bench::new("a-second").await;
    let address = free_address();
    started(&bench, &open_file(address, "")).await.unwrap();
    let (change, other) = (open_file(address, "  env: {A: b}\n"), open_file(address, "  env: {A: c}\n"));
    let second = tokio::time::timeout(Duration::from_secs(20), started(&bench, &other));
    let (ended, second) = while_replacing(&bench, &change, second).await;
    assert!(ended.is_none());
    let failure = second.expect("it waited").unwrap_err();
    assert_eq!(failure.code, "conflict");
    says(&failure.message, &["another vm apply --start replaces this service"]);
}

/// Row 15-34: with the contents that it had, whether it is started again or not.
#[tokio::test]
async fn the_original_definition_again_has_its_container() {
    for start in [true, false] {
        let bench = Bench::new(if start { "a-original" } else { "a-original-off" }).await;
        let address = free_address();
        let (text, change) = (open_file(address, ""), open_file(address, "  env: {A: b}\n"));
        started(&bench, &text).await.unwrap();
        let service = bench.store.service("web").unwrap();
        let (config, first) = (service.config().unwrap(), bench.container("web").1);
        assert!(while_replacing(&bench, &change, async {}).await.0.is_none(), "it was not interrupted");
        // Another limit, which that container can have too.
        let text = text.replace("memoryMiB: 128", if start { "memoryMiB: 129" } else { "memoryMiB: 128" });
        let record = || std::fs::read(service.dir().join("service-replacement.json")).unwrap();
        let left = record();
        let told = looked(&bench, &text).await.unwrap();
        assert!(told["rootDisk"] == "kept" && !warnings(&told).contains(LOST), "{told}");
        assert_eq!(record(), left);
        let answer = if start {
            started(&bench, &text).await.unwrap()
        } else {
            bench.stop("web").await.unwrap();
            applied(&bench, &text).await.unwrap()
        };
        assert!(!warnings(&answer).contains(LOST), "{answer}");
        assert_eq!(service.config().unwrap() == config, !start);
        assert_eq!(containers(&bench).iter().filter(|name| name.contains(".service.")).count(), 1);
        bench.start("web").await.unwrap();
        client(address).await.unwrap();
        let now = bench.container("web").1;
        assert!(now.starts_with(&first) && now.len() > first.len(), "{now:?} after {first:?}");
        assert!(service.settle().unwrap().is_none());
    }
}

/// The version of a killed `vm apply --start` has answered to a connection. That is
/// the one to go back to, also when a `vm apply` without a start comes next.
#[tokio::test]
async fn a_version_that_answered_is_not_forgotten_by_an_apply() {
    let bench = Bench::new("a-answered").await;
    let address = free_address();
    started(&bench, &open_file(address, "")).await.unwrap();
    assert!(while_replacing(&bench, &open_file(address, "  env: {A: b}\n"), async {}).await.0.is_none());
    bench.stop("web").await.unwrap();
    bench.open("web").await;
    client(address).await.unwrap();
    bench.stop("web").await.unwrap();
    let service = bench.store.service("web").unwrap();
    assert!(service.read::<Replacement>(Record::Replacement).unwrap().is_some());
    // The same container with another limit.
    let change = open_file(address, "  env: {A: b}\n").replace("memoryMiB: 128", "memoryMiB: 129");
    applied(&bench, &change).await.unwrap();
    assert!(service.settle().unwrap().is_none(), "it leads back to a version before that");
    assert_eq!(containers(&bench).iter().filter(|name| name.contains(".service.")).count(), 1);
}

/// A `vm delete` was cut off before it had removed the record of a replacement.
#[tokio::test]
async fn a_new_registration_has_no_earlier_version() {
    let bench = with_data("a-record").await;
    let service = bench.store.service("web").unwrap();
    let previous_config = service.config().unwrap().unwrap();
    let number = service.spec().unwrap().unwrap().number;
    deleted(&bench, false).await.unwrap();
    let left = Replacement { schema_version: 1, previous_config, was_stopped: false };
    service.write(Record::Replacement, &left).unwrap();
    applied(&bench, &file(DATA)).await.unwrap();
    assert!(service.read::<Replacement>(Record::Replacement).unwrap().is_none());
    assert_ne!(service.spec().unwrap().unwrap().number, number);
}

/// `vm status` tells what does not hold for the container that is there, and not for
/// the one of a change that was refused once that was made.
#[tokio::test]
async fn a_change_that_is_refused_leaves_what_was_not_applied() {
    let bench = Bench::new("a-told").await;
    let address = free_address();
    started(&bench, &open_file(address, "")).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let not_applied = vec![("cpus".to_owned(), Some("1".to_owned()))];
    service.update_holdings(|holdings| holdings.not_applied = not_applied.clone()).unwrap();
    let until = tokio::time::Instant::now() + Duration::from_secs(60);
    let change = open_file(address, "  env: {A: b}\n");
    let failure = asked(&bench, Request { start: true, until, ..request(&change) }).await.unwrap_err();
    says(&failure.message, &["of the time limit are left", "nothing was stopped or changed"]);
    assert_eq!(service.holdings().unwrap().unwrap().not_applied, not_applied);
}

/// Requirement 12.12: what a version that does not answer leaves behind.
#[tokio::test]
async fn a_version_that_does_not_answer_gives_way_and_its_data_stay() {
    let bench = Bench::within("a-back", HURRY).await;
    let address = free_address();
    started(&bench, &open_file(address, "")).await.unwrap();
    let service = bench.store.service("web").unwrap();
    let config = service.config().unwrap();
    let path = std::env::var("PATH").unwrap();
    let app = App { ready_after: None, prints: format!("PATH is {path}\n").into_bytes(), ..App::default() };
    bench.engine.image("next", FakeImage { app, ..Default::default() });
    let tags = bench.engine.snapshot().tags;
    let change = open_file(address, &format!("{DATA}  secretEnv: [PATH]\n")).replace("reference: app", "reference: next");
    let failure = started(&bench, &change).await.unwrap_err();
    let details = failure.details.unwrap();
    assert_eq!((&details["stage"], &details["dataDiskNotRolledBack"]), (&json!("start"), &json!(true)), "{details}");
    assert!(!details.to_string().contains(&path) && details["output"].to_string().contains("PATH is"), "{details}");
    says(&failure.message, &["the previous version of service web is back and answers", "the data volume", "stays in"]);
    assert_eq!(failure.message.matches("the previous version").count(), 1, "{}", failure.message);
    says(&warnings(&details), &["its size is fixed until vm delete --purge"]);
    assert_eq!((service.config().unwrap(), bench.engine.snapshot().tags), (config, tags));
    assert!(data(&bench.engine, &bench).is_some());
}

/// As on macOS, whose scripts are to work here: it is there only with a service
/// that `connects` names.
#[tokio::test]
async fn started_targets_are_told_when_there_are_some() {
    let bench = Bench::new("a-targets").await;
    let answer = started(&bench, &open_file(free_address(), "")).await.unwrap();
    assert!(answer["started"] == true && answer.get("startedTargets").is_none(), "{answer}");
    bench.add("db", &bench.app, "").await;
    let answer = started(&bench, &open_file(free_address(), "  connects: [db]\n")).await.unwrap();
    assert_eq!(answer["startedTargets"], json!([{"name": "db", "result": "ready", "message": null}]));
    let address = free_address();
    started(&bench, &open_file(address, "  connects: [db]\n")).await.unwrap();
    let told = looked(&bench, &open_file(address, "  connects: [db]\n  env: {A: b}\n")).await.unwrap();
    says(&warnings(&told), &["answers again, and longer when a service of connects has to start first"]);
}

/// Once, and only when there is something that an earlier version can miss.
#[tokio::test]
async fn a_replacement_says_that_the_data_stay() {
    let bench = Bench::new("a-notice").await;
    let address = free_address();
    let mut told = Vec::new();
    for lines in ["", DATA, "  data: {mountPoint: /data, sizeGiB: 1}\n  env: {A: b}\n"] {
        let answer = started(&bench, &open_file(address, lines)).await.unwrap();
        told.push(warnings(&answer).matches("the data volume is not part of a replacement").count());
    }
    assert_eq!(told, [0, 0, 1]);
}

/// Requirement 12.9: a first start that fails.
#[tokio::test]
async fn a_new_service_that_does_not_answer_stays_registered_and_stopped() {
    let bench = Bench::within("a-first", HURRY).await;
    bench.engine.app(App { ready_after: None, ..App::default() });
    let address = free_address();
    let failure = started(&bench, &open_file(address, "")).await.unwrap_err();
    says(&failure.message, &["service web stays registered and stopped"]);
    let details = failure.details.unwrap();
    assert_eq!((&details["stage"], &details["rolledBack"]), (&json!("start"), &Value::Null));
    assert!(bench.store.service("web").unwrap().is_registered().unwrap() && client(address).await.is_err());
}

/// `db` runs and leaves room for `web`; `no_room` takes it away.
async fn beside_db(label: &str) -> Bench {
    let bench = Bench::new(label).await;
    bench.add("db", &bench.app, "idleSeconds: 60").await;
    bench.start("db").await.unwrap();
    bench
}
fn no_room(bench: &Bench) {
    bench.engine.info("MemTotal", (255_u64 << 20).into());
}
/// All that a registration can leave in an engine.
fn there(bench: &Bench) -> impl PartialEq + std::fmt::Debug + use<> {
    let there = bench.engine.snapshot();
    let containers: Vec<_> = there.containers.into_keys().collect();
    let networks: Vec<_> = there.networks.into_iter().map(|network| format!("{network:?}")).collect();
    (containers, networks, there.volumes, there.tags)
}

/// Requirement 3.1: a registration that has no room is none, as on macOS.
#[tokio::test]
async fn a_first_start_without_room_registers_nothing() {
    let bench = beside_db("a-room").await;
    let service = bench.store.service("web").unwrap();
    no_room(&bench);
    let before = there(&bench);
    let failure = started(&bench, &open_file(free_address(), DATA)).await.unwrap_err();
    assert_eq!(failure.code, "admissionRefused", "{}", failure.message);
    says(&failure.message, &["service web was not registered or started", "running services: db"]);
    let details = failure.details.unwrap();
    assert_eq!((&details["stage"], &details["reasons"]), (&json!("stop"), &json!(["memory"])));
    assert_eq!((details["profile"].as_str(), details["dataDiskNotRolledBack"].as_bool()), (Some("web"), Some(false)));
    assert_eq!(there(&bench), before);
    assert!(!service.dir().exists() && bench.container("db").0);
    // Without a start nothing is judged, and one that was there stays as it was.
    applied(&bench, &file(DATA)).await.unwrap();
    let failure = started(&bench, &file(DATA)).await.unwrap_err();
    assert_eq!((failure.code.as_str(), service.is_registered().unwrap()), ("admissionRefused", true));
    assert!(data(&bench.engine, &bench).is_some(), "the volume of a service that was there");
}

/// Its volume and what is in it are the user's, also when the room goes late.
#[tokio::test]
async fn a_deleted_service_without_room_stays_deleted_with_its_data() {
    for is_late in [false, true] {
        let bench = beside_db(&format!("a-room-old-{is_late}")).await;
        started(&bench, &file(DATA)).await.unwrap();
        deleted(&bench, false).await.unwrap();
        let service = bench.store.service("web").unwrap();
        let (before, lines) = (there(&bench), data(&bench.engine, &bench).unwrap());
        assert_eq!(lines.len(), 1);
        let failure = without_room(&bench, is_late).await;
        says(&failure.message, &["service web was not registered"]);
        assert_eq!((there(&bench), data(&bench.engine, &bench)), (before, Some(lines)));
        assert!(!service.is_registered().unwrap() && service.is_deleted().unwrap());
        // And it comes back with them.
        bench.engine.info("MemTotal", (4096_u64 << 20).into());
        started(&bench, &file(DATA)).await.unwrap();
        assert_eq!(data(&bench.engine, &bench).unwrap().len(), 2);
    }
}
/// `is_late`: the room goes while the container is being made.
async fn without_room(bench: &Bench, is_late: bool) -> Failure {
    if !is_late {
        no_room(bench);
        return started(bench, &file(DATA)).await.unwrap_err();
    }
    let creates = creates(bench);
    bench.engine.fail(&creates, 1, When::After, How::Hold);
    let asked = bench.engine.requests().len();
    let text = file(DATA);
    let (answer, ()) = tokio::join!(started(bench, &text), async {
        let made = async || bench.engine.requests()[asked..].iter().any(|one| one.starts_with(&creates));
        until("the container is made", made).await;
        no_room(bench);
        bench.engine.release();
    });
    let failure = answer.unwrap_err();
    assert_eq!(failure.code, "admissionRefused", "{}", failure.message);
    failure
}
#[tokio::test]
async fn a_first_start_that_loses_its_room_takes_back_what_it_made() {
    let bench = beside_db("a-room-late").await;
    let before = there(&bench);
    let failure = without_room(&bench, true).await;
    says(&failure.message, &["service web was not registered, and what was made for it is removed"]);
    assert_eq!(failure.details.unwrap()["dataDiskNotRolledBack"], false);
    assert_eq!(there(&bench), before);
    assert!(!bench.store.service("web").unwrap().dir().exists() && bench.container("db").0);
}
/// Nothing was made yet, so nothing goes: neither the container that `vm delete
/// --forget` left, with the files that are only in it, nor the data.
#[tokio::test]
async fn a_first_start_without_room_removes_nothing_that_a_forget_left() {
    let bench = beside_db("a-room-forgot").await;
    started(&bench, &file(DATA)).await.unwrap();
    forgotten(&bench).await.unwrap();
    let before = there(&bench);
    no_room(&bench);
    let failure = started(&bench, &file(DATA)).await.unwrap_err();
    assert_eq!(failure.code, "admissionRefused", "{}", failure.message);
    says(&failure.message, &["service web was not registered or started"]);
    assert_eq!(there(&bench), before);
    assert!(!bench.store.service("web").unwrap().dir().exists());
    // It is not on any more, and nobody else says so.
    let web = containers(&bench).into_iter().find(|name| name.contains(".web.service.")).unwrap();
    says(&warnings(&failure.details.unwrap()), &["is stopped and stays", web.trim_start_matches('/')]);
    // The next one takes its place.
    bench.engine.info("MemTotal", (4096_u64 << 20).into());
    started(&bench, &file(DATA)).await.unwrap();
    assert_eq!(data(&bench.engine, &bench).unwrap().len(), 2);
    assert!(!containers(&bench).contains(&web));
}
/// Whatever fails from the tag of the next image to the removal of the old
/// container: only that tag was made, and it goes unless it was there before.
#[tokio::test]
async fn a_registration_that_replaced_nothing_yet_removes_nothing_that_a_forget_left() {
    let run = async |(image, nth, when): (&str, usize, When)| {
        let what = format!("{image} {nth} {when:?}");
        let bench = Bench::new(&format!("a-left-{image}-{nth}-{when:?}")).await;
        bench.engine.image("other", FakeImage { user: "7".into(), ..FakeImage::default() });
        applied(&bench, &file(DATA)).await.unwrap();
        forgotten(&bench).await.unwrap();
        let next = file(DATA).replace("reference: app", &format!("reference: {image}"));
        let (before, asked) = (there(&bench), bench.engine.requests().len());
        if nth > 0 {
            bench.engine.fail("", nth, when, How::Status(500, "no space left"));
        }
        let answer = applied(&bench, &next).await;
        let requests = bench.engine.requests()[asked..].to_vec();
        bench.engine.mend();
        if nth > 0 {
            let (request, failure) = (&requests[nth - 1], answer.unwrap_err());
            assert_eq!(there(&bench), before, "{what}: {request}: {}", failure.message);
            assert!(!bench.store.service("web").unwrap().dir().exists(), "{what}");
            applied(&bench, &next).await.unwrap();
        }
        requests
    };
    let mut runs = Vec::new();
    for image in ["app", "other"] {
        let requests = run((image, 0, When::Before)).await;
        let position = |from: usize, part: &str| {
            from + 1 + requests[from..].iter().position(|one| one.contains(part)).unwrap_or_else(|| panic!("{part}: {requests:#?}"))
        };
        let tag = position(0, "/tag?repo=hamn-service");
        let removal = position(tag, "DELETE /containers/");
        runs.extend((tag - 1..=removal).map(|nth| (image, nth, When::Before)));
        runs.extend((tag - 1..removal).map(|nth| (image, nth, When::After)));
    }
    stream::iter(runs).map(run).buffer_unordered(8).collect::<Vec<_>>().await;
}
/// From the removal of the old container on: its files are gone, which nobody else
/// says, and the next registration finds nothing in its way.
#[tokio::test]
async fn a_registration_that_fails_after_the_old_container_says_that_it_is_gone() {
    let run = async |(nth, when): (usize, When)| {
        let bench = Bench::new(&format!("a-gone-{nth}-{when:?}")).await;
        bench.engine.image("other", FakeImage { user: "7".into(), ..FakeImage::default() });
        applied(&bench, &file(DATA)).await.unwrap();
        let (engine, name) = (bench.docker("web").await, containers(&bench).remove(0));
        // The next one can have the same name.
        let old = engine.container(&name).await.unwrap().unwrap().id;
        forgotten(&bench).await.unwrap();
        let next = file(DATA).replace("reference: app", "reference: other");
        let asked = bench.engine.requests().len();
        if nth > 0 {
            bench.engine.fail("", nth, when, How::Status(500, "no space left"));
        }
        let answer = applied(&bench, &next).await;
        let requests = bench.engine.requests()[asked..].to_vec();
        bench.engine.mend();
        if nth > 0 {
            let what = format!("{nth} {when:?} {}", requests[nth - 1]);
            assert!(engine.container(&old).await.unwrap().is_none(), "{what}");
            // A refusal to give the old tag to another image stops nothing.
            assert_eq!(answer.is_ok(), what.contains("POST /images/create"), "{what}");
            if let Err(failure) = answer {
                let told = warnings(&failure.details.unwrap_or_default());
                says(&told, &[name.trim_start_matches('/'), "is removed"]);
                applied(&bench, &next).await.unwrap_or_else(|failure| panic!("{what}: {}", failure.message));
            }
            let left = bench.engine.snapshot();
            assert_eq!((containers(&bench).len(), left.networks.len(), left.volumes.len()), (1, 1, 1), "{what}");
            assert_eq!(engine.labelled_images().await.unwrap(), [], "{what}");
            assert!(deleted(&bench, true).await.is_ok(), "{what}");
            let left = bench.engine.snapshot();
            assert_eq!((left.containers.len(), left.networks.len(), left.volumes.len()), (0, 0, 0), "{what}");
            assert!(!left.tags.iter().any(|tag| tag.starts_with("hamn-service/")), "{what}: {:?}", left.tags);
        }
        requests
    };
    let requests = run((0, When::Before)).await;
    // Those before the tag are of helpers.
    let tag = requests.iter().position(|one| one.contains("/tag?repo=hamn-service")).unwrap();
    let removal = tag + 1 + requests[tag..].iter().position(|one| one.starts_with("DELETE /containers/")).unwrap();
    let last = 1 + requests.iter().rposition(|one| one.starts_with("DELETE /images/")).unwrap();
    assert!(last > removal, "{requests:#?}");
    let runs = (removal..=last).flat_map(|nth| [(nth, When::Before), (nth, When::After)]).skip(1);
    stream::iter(runs).map(run).buffer_unordered(8).collect::<Vec<_>>().await;
}
/// The container of `web`, as a sentence names it.
fn own_container(bench: &Bench) -> String {
    let name = containers(bench).into_iter().find(|name| name.contains(".web.service.")).unwrap();
    name.trim_start_matches('/').to_owned()
}
fn says_that_it_is_gone(told: &str, name: &str) {
    let sentence = format!(
        "container {name}, which an earlier registration of service web left, is removed, with the files that were only in it"
    );
    assert_eq!(told.matches(&sentence).count(), 1, "{sentence:?} is not once in: {told}");
}
/// The same when nothing fails. A container that never ran has no such files.
#[tokio::test]
async fn a_registration_says_that_the_old_container_is_gone() {
    for has_run in [true, false] {
        let bench = Bench::new(&format!("a-replaced-{has_run}")).await;
        let first = if has_run { started(&bench, &file(DATA)).await } else { applied(&bench, &file(DATA)).await };
        first.unwrap();
        let name = own_container(&bench);
        forgotten(&bench).await.unwrap();
        let told = warnings(&applied(&bench, &file(DATA)).await.unwrap());
        assert_ne!(own_container(&bench), name);
        if has_run {
            says_that_it_is_gone(&told, &name);
        } else {
            assert!(!told.contains(&name), "{told}");
        }
    }
}
/// The registration was taken back, and the old container stays gone.
#[tokio::test]
async fn a_first_start_that_loses_its_room_says_that_the_old_container_is_gone() {
    let bench = beside_db("a-room-gone").await;
    started(&bench, &file(DATA)).await.unwrap();
    let name = own_container(&bench);
    forgotten(&bench).await.unwrap();
    let failure = without_room(&bench, true).await;
    says(&failure.message, &["service web was not registered, and what was made for it is removed"]);
    assert!(!containers(&bench).iter().any(|name| name.contains(".web.service.")));
    says_that_it_is_gone(&warnings(&failure.details.unwrap()), &name);
}
/// The service comes back to an engine where `vm delete --forget` left a container,
/// and does not start there.
#[tokio::test]
async fn a_move_whose_start_fails_says_that_the_old_container_is_gone() {
    let second = FakeEngine::start().await;
    second.info("ID", "second".into());
    let bench = Bench::beside("a-move-gone", &second).await;
    started(&bench, &file("")).await.unwrap();
    let name = own_container(&bench);
    forgotten(&bench).await.unwrap();
    let app = second.image("app", FakeImage::default());
    bench.add_beside("web", &app, "").await;
    for there in second.snapshot().containers.keys() {
        bench.docker("web").await.remove(there).await.unwrap();
    }
    bench.engine.info("MemTotal", (64_u64 << 20).into());
    let failure = started(&bench, &file("")).await.unwrap_err();
    says(&failure.message, &["service web stays registered and stopped"]);
    says_that_it_is_gone(&warnings(&failure.details.unwrap()), &name);
}
/// A service without data moves, and was started and stopped in the old engine after
/// that was looked at. Whatever becomes of the move, its container there goes first.
#[tokio::test]
async fn a_move_says_that_a_container_made_meanwhile_is_gone() {
    for fault in ["", "POST /containers/create", "DELETE /networks/"] {
        let second = FakeEngine::start().await;
        second.info("ID", "second".into());
        let bench = Bench::beside(&format!("a-move-made-{}", fault.len()), &second).await;
        let app = second.image("app", FakeImage::default());
        bench.add_beside("web", &app, "").await;
        let old = bench.docker("web").await;
        for there in second.snapshot().containers.keys() {
            old.remove(there).await.unwrap();
        }
        let look = "GET /images/app/json";
        bench.engine.fail(look, 1, When::Before, How::Hold);
        let text = file("");
        let (answer, name) = tokio::join!(applied(&bench, &text), async {
            until("it looks for the image", async || bench.engine.requests().iter().any(|one| one.starts_with(look))).await;
            bench.start("web").await.unwrap();
            bench.stop("web").await.unwrap();
            let there = second.snapshot().containers.into_keys().find(|name| name.contains(".web.service.")).unwrap();
            let refusal = || How::Status(500, "no space left");
            match fault {
                "" => {}
                "POST /containers/create" => bench.engine.fail(&creates(&bench), 1, When::Before, refusal()),
                fault => second.fail(fault, 1, When::Before, refusal()),
            }
            bench.engine.release();
            there.trim_start_matches('/').to_owned()
        });
        assert!(!second.snapshot().containers.keys().any(|there| there.contains(&name)), "{fault}");
        let told = match answer {
            Ok(answer) if fault.is_empty() => warnings(&answer),
            answer => warnings(&answer.unwrap_err().details.unwrap()),
        };
        if fault == "DELETE /networks/" {
            says(&told, &[&format!("container {name}"), "may be removed, with the files that were only in it"]);
        } else {
            says_that_it_is_gone(&told, &name);
        }
    }
}
/// The engine fails again when what is left is looked for: then nobody knows whether
/// the old container is there, once its removal can have begun.
#[tokio::test]
async fn a_registration_that_cannot_look_says_that_the_old_container_may_be_gone() {
    const LISTS: &str = "GET /containers/json";
    let run = async |label: &str, faults: &[(&str, usize, How)]| {
        let bench = Bench::new(&format!("a-look-{label}")).await;
        bench.engine.image("other", FakeImage { user: "7".into(), ..FakeImage::default() });
        applied(&bench, &file(DATA)).await.unwrap();
        let name = containers(&bench).remove(0);
        forgotten(&bench).await.unwrap();
        let next = file(DATA).replace("reference: app", "reference: other");
        let asked = bench.engine.requests().len();
        for (request, nth, how) in faults {
            bench.engine.fail(request, *nth, When::After, how.clone());
        }
        let told = applied(&bench, &next).await.map_err(|failure| warnings(&failure.details.unwrap_or_default()));
        let requests = bench.engine.requests()[asked..].to_vec();
        bench.engine.mend();
        if told.is_err() {
            applied(&bench, &next).await.unwrap_or_else(|failure| panic!("{label}: {}", failure.message));
        }
        (told.map(drop), name.trim_start_matches('/').to_owned(), requests)
    };
    let (_, _, requests) = run("all", &[]).await;
    let tag = 1 + requests.iter().position(|one| one.contains("/tag?repo=hamn-service")).unwrap();
    let removal = tag + 1 + requests[tag..].iter().position(|one| one.starts_with("DELETE /containers/")).unwrap();
    for (nth, may_be_gone) in [(tag, false), (removal, true)] {
        let first = ("", nth, How::Status(500, "no space left"));
        let lists = |requests: &[String]| requests.iter().filter(|one| one.starts_with(LISTS)).count();
        let (_, _, requests) = run(&format!("{nth}"), std::slice::from_ref(&first)).await;
        let (before, all) = (lists(&requests[..nth]), lists(&requests));
        assert!(all > before + 1, "{requests:#?}");
        // That of the first look, and that of the last one.
        for list in [before + 1, all] {
            let faults = [first.clone(), (LISTS, list, How::Answer(b"no JSON".into()))];
            let (told, name, _) = run(&format!("{nth}-{list}"), &faults).await;
            let told = told.unwrap_err();
            assert_eq!(told.contains(&format!("container {name}")), may_be_gone, "{nth}, list {list}: {told}");
            assert_eq!(told.contains("may be removed"), may_be_gone, "{nth}, list {list}: {told}");
        }
    }
}
/// It can have written data.
#[tokio::test]
async fn a_first_start_that_loses_its_room_removes_nothing_that_ran() {
    let bench = beside_db("a-room-ran").await;
    let creates = creates(&bench);
    bench.engine.fail(&creates, 1, When::After, How::Hold);
    let text = file(DATA);
    let (answer, ()) = tokio::join!(started(&bench, &text), async {
        let made = async || bench.engine.requests().iter().any(|one| one.starts_with(&creates));
        until("the container is made", made).await;
        let engine = bench.docker("db").await;
        let name = containers(&bench).into_iter().find(|name| name.contains("web")).unwrap();
        engine.start(&name).await.unwrap();
        engine.stop(&name, Duration::ZERO).await.unwrap();
        no_room(&bench);
        bench.engine.release();
    });
    let failure = answer.unwrap_err();
    assert_eq!(failure.code, "admissionRefused", "{}", failure.message);
    says(&failure.message, &["service web stays registered: it was started in the meantime"]);
    assert!(bench.store.service("web").unwrap().is_registered().unwrap());
    assert_eq!(data(&bench.engine, &bench).unwrap().len(), 1);
}
/// Before a build, which can take minutes.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_first_start_without_room_makes_nothing_when_the_kernel_is_known() {
    let bench = Bench::new("a-room-early").await;
    let boot = crate::service::clock::boot().unwrap();
    bench.engine.says("machine", &format!("boot_id {boot}\nmem_available_kib 1048576\n"), Some(0));
    bench.add("db", &bench.app, "idleSeconds: 60").await;
    bench.start("db").await.unwrap();
    no_room(&bench);
    let asked = bench.engine.requests().len();
    let failure = started(&bench, &file("")).await.unwrap_err();
    assert_eq!(failure.code, "admissionRefused", "{}", failure.message);
    let changes: Vec<_> = bench.engine.requests().split_off(asked).into_iter().filter(|one| !one.starts_with("GET ")).collect();
    assert_eq!(changes, [""; 0]);
}

/// Whatever fails, the engine has what it had, nothing is registered, and a new
/// data volume is named.
#[tokio::test]
async fn a_failure_leaves_nothing_but_the_volume_that_it_names() {
    let run = async |nth: usize| {
        let bench = Bench::new(&format!("a-{nth}")).await;
        let service = bench.store.service("web").unwrap();
        let tags = |tags: Vec<String>| tags.into_iter().filter(|tag| !tag.contains("hamn-helper/")).collect::<Vec<_>>();
        let before = bench.engine.snapshot();
        if nth > 0 {
            bench.engine.fail("", nth, When::After, How::Status(500, "no"));
        }
        let answer = applied(&bench, &file(DATA)).await;
        if let Err(failure) = &answer {
            let left = bench.engine.snapshot();
            assert!(!service.is_registered().unwrap(), "request {nth}");
            assert_eq!((left.containers, left.networks), (before.containers, before.networks), "request {nth}");
            assert_eq!(tags(left.tags), tags(before.tags), "request {nth}");
            let named = failure.message.contains(&volume(&bench));
            assert_eq!(named, !left.volumes.is_empty(), "request {nth}: {}", failure.message);
            assert!(service.dir().exists() == !left.volumes.is_empty(), "request {nth}");
            applied(&bench, &file(DATA)).await.unwrap();
        }
        (answer.is_ok(), bench.engine.requests().len())
    };
    let (is_registered, requests) = run(0).await;
    assert!(is_registered && requests > 5);
    stream::iter(1..=requests).map(run).buffer_unordered(8).collect::<Vec<_>>().await;
}

/// The same for the commands on a service that is there: the volume and what is
/// in it are the same after each failure, and the command again comes to its end.
#[tokio::test]
async fn every_request_may_fail() {
    for operation in ["change", "reset", "delete"] {
        let run = async |nth: usize| {
            let bench = with_data(&format!("a-{operation}{nth}")).await;
            let there = data(&bench.engine, &bench);
            let perform = async || match operation {
                "change" => applied(&bench, &file(&format!("{DATA}  env: {{A: b}}\n"))).await,
                "reset" => reset(&bench).await,
                _ => deleted(&bench, false).await,
            };
            let asked = bench.engine.requests().len();
            if nth > 0 {
                bench.engine.fail("", nth, When::After, How::Status(500, "no"));
            }
            let first = perform().await;
            let requests = bench.engine.requests().len() - asked;
            assert_eq!(data(&bench.engine, &bench), there, "{operation}, request {nth}");
            bench.engine.mend();
            if operation == "change" && first.is_err() {
                // What it was before it still is, and starts.
                bench.start("web").await.unwrap_or_else(|failure| panic!("request {nth}: {}", failure.message));
                bench.stop("web").await.unwrap();
            }
            perform().await.unwrap_or_else(|failure| panic!("{operation}, request {nth}: {}", failure.message));
            let left = bench.engine.snapshot();
            let own = left.containers.keys().filter(|name| name.contains(".service.")).count();
            assert_eq!((own, left.volumes.len()), (usize::from(operation != "delete"), 1), "{operation}, request {nth}");
            (first.is_ok(), requests)
        };
        let (is_done, requests) = run(0).await;
        assert!(is_done && requests > 5, "{operation}");
        stream::iter(1..=requests).map(run).buffer_unordered(8).collect::<Vec<_>>().await;
    }
}

/// Requirement 12.4 for the engine of the record, while another one is chosen now.
#[tokio::test]
async fn a_recorded_engine_that_is_off_is_not_started_for_a_move() {
    let second = FakeEngine::start().await;
    second.info("ID", "second".into());
    let bench = Bench::beside("a-off", &second).await;
    let app = second.image("app", FakeImage::default());
    bench.add_beside("web", &app, "data: {mountPoint: /data, sizeGiB: 1}").await;
    let mut context = bench.context("web");
    context.engines.waiting = vec![Place::Unix("/second/docker.sock".into())];
    let asked = second.requests().len();
    for dry_run in [true, false] {
        let request = Request { dry_run, ..request(&file(DATA)) };
        let failure = apply(&context, &bench.openers, request, &CancellationToken::new(), None).await.unwrap_err();
        assert_eq!(second.requests()[asked..], [""; 0], "dry_run {dry_run}: {}", failure.message);
        assert_eq!(failure.code, "conflict");
        says(&failure.message, &["unix:///second/docker.sock", "is off", "docker --host unix:///second/docker.sock version"]);
    }
}

/// Docker was installed again since the `vm delete`: another engine is at the
/// address, and nobody knows whether the first one is still somewhere.
#[tokio::test]
async fn data_of_an_engine_that_was_replaced_are_not_said_to_be_in_the_next_one() {
    let bench = Bench::new("a-again").await;
    applied(&bench, &file(DATA)).await.unwrap();
    deleted(&bench, false).await.unwrap();
    let second = FakeEngine::start().await;
    second.info("ID", "second".into());
    second.image("app", FakeImage::default());
    let mut context = bench.context("web");
    let place = context.service().holdings().unwrap().unwrap().place;
    context.engines.besides.push((place, second.address()));
    let answer = apply(&context, &bench.openers, request(&file(DATA)), &CancellationToken::new(), None).await.unwrap();
    says(&warnings(&answer), &["the data volume ", " is new", "is another engine than before", "does not have the earlier data"]);
    assert!(!warnings(&answer).contains("stays in"), "{answer}");
}
/// The ID of an engine can change while its volumes stay, as when its `engine-id`
/// is lost or its folder comes from a backup.
#[tokio::test]
async fn data_that_an_engine_with_another_id_has_are_not_said_to_be_missing() {
    for has_data in [false, true] {
        let bench = Bench::new(&format!("a-new-id-{has_data}")).await;
        started(&bench, &file(DATA)).await.unwrap();
        bench.stop("web").await.unwrap();
        deleted(&bench, false).await.unwrap();
        bench.engine.info("ID", "another".into());
        let answer = started(&bench, &file(if has_data { DATA } else { "" })).await.unwrap();
        let told = warnings(&answer);
        if has_data {
            says(&told, &["its contents are used"]);
            assert!(!told.contains("is another engine"), "{told}");
        } else {
            says(&told, &["is another engine than before", "was not looked for", &volume(&bench)]);
        }
        assert!(!told.contains("does not have the earlier data") && !told.contains("stays in"), "{told}");
        assert_eq!(data(&bench.engine, &bench).unwrap().len(), if has_data { 2 } else { 1 }, "{told}");
    }
}

/// On Windows, with a definition for the engine in the distribution `Ubuntu`.
mod in_wsl {
    use super::*;
    use crate::service::wsl::tests::Installed;
    use std::sync::Arc;

    const SOCKET: &str = "/var/run/docker.sock";
    fn wsl_file(lines: &str) -> String {
        file(lines).replace("profile: default", "profile: ubuntu")
    }
    fn wsl_place(distribution: &str) -> Place {
        Place::Wsl { distribution: distribution.into(), socket: SOCKET.into() }
    }
    async fn bench(label: &str) -> (Bench, Arc<Installed>) {
        let (bench, wsl) = Bench::in_wsl(label).await;
        wsl.says("docker context inspect", Ok("unix:///var/run/docker.sock\n"));
        (bench, wsl)
    }
    fn available(bench: &Bench, bytes: u64) {
        *bench.engines.windows.instead.as_ref().unwrap().available_bytes.lock().unwrap() = Some(bytes);
    }
    async fn is_on(bench: &Bench, distribution: &str) -> bool {
        bench.engines.windows.is_running(distribution).await.unwrap()
    }
    const STARTED: &str = "the distribution Ubuntu was off and was started";

    /// Requirements 15.2 and 15.8.
    #[tokio::test]
    async fn a_service_is_registered_in_the_engine_of_a_distribution() {
        let (bench, wsl) = bench("w-register").await;
        wsl.turn("Ubuntu", false);
        let failure = looked(&bench, &wsl_file("")).await.unwrap_err();
        assert_eq!(failure.code, "dockerUnreachable");
        says(&failure.message, &["the distribution Ubuntu is off", "vm start --profile Ubuntu"]);
        assert!(!is_on(&bench, "Ubuntu").await && !bench.store.root.exists());

        let answer = applied(&bench, &wsl_file(DATA)).await.unwrap();
        says(&warnings(&answer), &[STARTED]);
        assert!(!warnings(&answer).contains("kernel of this computer"), "{answer}");
        assert_eq!(answer["action"], "create");
        let service = bench.store.service("web").unwrap();
        assert_eq!(service.holdings().unwrap().unwrap().place, wsl_place("Ubuntu"));

        let address = free_address();
        let open = open_file(address, DATA).replace("profile: default", "profile: Ubuntu");
        let answer = looked(&bench, &open).await.unwrap();
        assert_eq!((&answer["action"], &answer["rootDisk"]), (&json!("configure"), &json!("kept")), "{answer}");
        let answer = started(&bench, &open).await.unwrap();
        assert!(!warnings(&answer).contains(STARTED), "{answer}");
        client(address).await.unwrap();
        // A version that replaces one which runs.
        let next = open.replace("idleSeconds: 60", "idleSeconds: 60\n  env: {A: b}");
        started(&bench, &next).await.unwrap();
        client(address).await.unwrap();
        assert_eq!(data(&bench.engine, &bench).unwrap().len(), 2, "the data stay");
    }

    /// Requirement 15.12: neither a distribution nor an image before the memory.
    #[tokio::test]
    async fn a_start_without_the_memory_of_windows_begins_nothing() {
        let (bench, wsl) = bench("w-memory").await;
        wsl.turn("Ubuntu", false);
        available(&bench, (128 << 20) - 1);
        let file = wsl_file("").replace("reference: app", "reference: far");
        let failure = started(&bench, &file).await.unwrap_err();
        assert_eq!(failure.code, "admissionRefused");
        says(&failure.message, &["nothing was changed: ", "Windows has less than the 128 MiB of this service available"]);
        let details = failure.details.unwrap();
        assert_eq!((&details["reasons"], &details["stage"]), (&json!(["memoryPressure"]), &json!("stop")));
        assert!(!is_on(&bench, "Ubuntu").await && bench.engine.requests().is_empty() && !bench.store.root.exists());
        // Without a start it needs none.
        applied(&bench, &wsl_file("")).await.unwrap();

        // One that runs gives back what it uses, so its replacement is judged with
        // that, and goes on when there is no room.
        available(&bench, 4 << 30);
        started(&bench, &wsl_file("")).await.unwrap();
        available(&bench, 0);
        let failure = started(&bench, &wsl_file("  env: {A: b}\n")).await.unwrap_err();
        says(&failure.message, &["the new settings do not fit beside what runs"]);
        assert!(bench.container("web").0);
    }

    /// Requirement 15.11.
    #[tokio::test]
    async fn a_reset_and_a_delete_start_a_distribution_and_say_so() {
        for operation in ["reset", "delete", "purge"] {
            let (bench, wsl) = bench(&format!("w-off-{operation}")).await;
            started(&bench, &wsl_file(DATA)).await.unwrap();
            bench.stop("web").await.unwrap();
            wsl.turn("Ubuntu", false);
            let old = containers(&bench);
            let answer = match operation {
                "reset" => reset(&bench).await,
                _ => deleted(&bench, operation == "purge").await,
            };
            says(&warnings(&answer.unwrap()), &[STARTED]);
            let left = containers(&bench);
            assert_eq!((left.len(), left == old), (usize::from(operation == "reset"), false), "{operation}");
            assert_eq!(data(&bench.engine, &bench).is_some(), operation != "purge");
        }
    }

    /// Requirement 12.20: a distribution may take a minute to start.
    #[tokio::test]
    async fn a_cancel_does_not_wait_for_the_start_of_a_distribution() {
        let run = async |operation: &str| {
            let (bench, wsl) = bench(&format!("w-cancel-{operation}")).await;
            if operation != "apply" {
                applied(&bench, &wsl_file(DATA)).await.unwrap();
            }
            wsl.turn("Ubuntu", false);
            bench.engine.off(false);
            let (context, cancel, begun) = (bench.context("web"), CancellationToken::new(), std::time::Instant::now());
            let work = async {
                match operation {
                    "apply" => apply(&context, &bench.openers, request(&wsl_file(DATA)), &cancel, None).await,
                    "reset" => commands::reset(&context, &bench.openers, &cancel).await,
                    _ => commands::delete(&context, &bench.openers, true, &cancel).await,
                }
            };
            let (ended, ()) = tokio::join!(work, async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                cancel.cancel();
            });
            let failure = ended.unwrap_err();
            assert_eq!(failure.code, "cancelled", "{operation}: {}", failure.message);
            assert!((1..5).contains(&begun.elapsed().as_secs()), "{operation}: {:?}", begun.elapsed());
            if operation == "apply" {
                says(&warnings(&failure.details.unwrap()), &[STARTED]);
                assert!(!bench.store.service("web").unwrap().dir().exists());
            } else {
                says(&failure.message, &[STARTED]);
                assert!(bench.store.service("web").unwrap().holdings().unwrap().unwrap().volume.is_some());
            }
        };
        tokio::join!(run("apply"), run("reset"), run("delete"));
    }

    /// Requirement 15.11: the container and the data went with it.
    #[tokio::test]
    async fn a_service_of_a_distribution_that_is_gone_can_be_deleted_and_begun_again() {
        let (mut bench, wsl) = Bench::in_wsl("w-gone").await;
        wsl.says("docker context inspect", Ok("unix:///var/run/docker.sock\n"));
        let second = FakeEngine::start().await;
        second.image("app", FakeImage::default());
        started(&bench, &wsl_file(DATA)).await.unwrap();
        wsl.remove("Ubuntu");
        bench.engine.off(true);
        let before = bench.engine.requests().len();

        let failure = reset(&bench).await.unwrap_err();
        assert_eq!(failure.code, "notFound");
        says(&failure.message, &["in the distribution Ubuntu is gone with its distribution", "vm delete --profile web"]);
        assert!(bench.report("web").await.is_none(), "its address is closed");
        // The engine of Windows, which is another one.
        bench.engines.besides.push((Place::Pipe("docker_engine".into()), second.address()));
        let failure = applied(&bench, &file(DATA)).await.unwrap_err();
        assert_eq!(failure.code, "conflict");
        says(&failure.message, &["the distribution Ubuntu, which is gone", "vm delete --profile web first"]);

        let answer = deleted(&bench, false).await.unwrap();
        says(&warnings(&answer), &["so are the container and the data of service web"]);
        assert_eq!(bench.engine.requests().len(), before, "nobody can answer there");
        let answer = applied(&bench, &file(DATA)).await.unwrap();
        says(&warnings(&answer), &["is new; data.sizeGiB is fixed"]);
        assert!(!warnings(&answer).contains("was not moved"), "{answer}");
        bench.engines.besides.clear();
        assert!(second.snapshot().volumes.contains_key(&volume(&bench)));
    }
    #[tokio::test]
    async fn a_purge_after_the_distribution_is_gone_leaves_no_folder() {
        let (bench, wsl) = bench("w-gone-purge").await;
        applied(&bench, &wsl_file(DATA)).await.unwrap();
        wsl.fails(true);
        // Nobody knows whether it is gone.
        deleted(&bench, true).await.unwrap_err();
        assert!(bench.store.service("web").unwrap().holdings().unwrap().unwrap().volume.is_some());
        wsl.fails(false);
        wsl.remove("Ubuntu");
        assert_eq!(deleted(&bench, true).await.unwrap()["purged"], true);
        assert!(!bench.store.service("web").unwrap().dir().exists());
    }

    /// Only a reset or a delete may start one that is off.
    #[tokio::test]
    async fn a_move_starts_no_distribution_to_look_for_what_is_there() {
        let (mut bench, wsl) = bench("w-move").await;
        let second = FakeEngine::start().await;
        second.image("app", FakeImage::default());
        applied(&bench, &wsl_file("")).await.unwrap();
        wsl.turn("Ubuntu", false);
        bench.engines.besides.push((Place::Pipe("docker_engine".into()), second.address()));
        for dry_run in [true, false] {
            let failure = asked(&bench, Request { dry_run, ..request(&file("")) }).await.unwrap_err();
            assert_eq!(failure.code, "conflict");
            says(&failure.message, &["the distribution Ubuntu is off"]);
        }
        assert!(!is_on(&bench, "Ubuntu").await);
    }

    /// Requirement 13.28 on Windows, and what comes after it.
    #[tokio::test]
    async fn a_purge_of_what_nobody_records_names_the_distributions_that_it_did_not_ask() {
        let (bench, wsl) = bench("w-forget").await;
        applied(&bench, &wsl_file(DATA)).await.unwrap();
        wsl.turn("Ubuntu", false);
        let answer = forgotten(&bench).await.unwrap();
        says(&warnings(&answer), &["wsl -d Ubuntu docker --host unix:///var/run/docker.sock ps --all --filter "]);
        assert_eq!(answer["mayBeLeft"]["volume"], volume(&bench));
        assert!(!is_on(&bench, "Ubuntu").await);
        let volume = volume(&bench);

        // The engine of Windows has nothing of it.
        let mut bench = bench;
        let second = FakeEngine::start().await;
        bench.engines.besides.push((Place::Pipe("docker_engine".into()), second.address()));
        let answer = deleted(&bench, true).await.unwrap();
        assert_eq!((&answer["purged"], &answer["alreadyAbsent"]), (&json!(false), &json!(true)));
        says(&warnings(&answer), &["the distributions Ubuntu were not asked for it", &volume]);
        assert!(!is_on(&bench, "Ubuntu").await && data(&bench.engine, &bench).is_some());
        // WSL that fails does not tell that there is none.
        wsl.fails(true);
        let answer = deleted(&bench, true).await.unwrap();
        assert_eq!(answer["purged"], false, "{answer}");
        says(&warnings(&answer), &["the distributions of WSL are not known: ", "Wsl/0x80070422"]);
        wsl.fails(false);
        wsl.remove("Ubuntu");
        assert_eq!(deleted(&bench, true).await.unwrap()["purged"], true);
    }
    #[tokio::test]
    async fn a_purge_is_not_for_a_distribution() {
        let (bench, _wsl) = Bench::in_wsl("w-named").await;
        let context = bench.context("ubuntu");
        let failure = commands::delete(&context, &bench.openers, true, &CancellationToken::new()).await.unwrap_err();
        assert_eq!(failure.code, "notFound");
        assert!(bench.engine.requests().is_empty());
    }
    /// Whether the container of `web` runs.
    fn runs(bench: &Bench) -> bool {
        let all = bench.engine.snapshot().containers;
        all.into_iter().any(|(name, (running, _))| running && name.contains(".web.service."))
    }

    /// Requirement 15.11 holds only for an engine that goes with its distribution:
    /// one that goes on would have containers that count as stopped, and data that
    /// count as gone. A distribution of Docker Desktop has a socket of its engine.
    #[tokio::test]
    async fn the_engine_of_docker_desktop_is_refused_under_the_name_of_a_distribution() {
        let (bench, wsl) = bench("w-desktop").await;
        wsl.turn("Ubuntu", false);
        // As its documentation shows `docker info`; not seen on a device.
        bench.engine.info("OperatingSystem", json!("Docker Desktop"));
        let failure = started(&bench, &wsl_file(DATA)).await.unwrap_err();
        assert_eq!(failure.code, "configurationInvalid", "{}", failure.message);
        says(&failure.message, &["the distribution Ubuntu", "use image.profile default"]);
        says(&warnings(failure.details.as_ref().unwrap()), &[STARTED]);
        assert!(containers(&bench).is_empty() && !bench.store.service("web").unwrap().dir().exists());
        let mut bench = bench;
        bench.engines.besides.push((Place::Pipe("docker_engine".into()), bench.engine.address()));
        applied(&bench, &file(DATA)).await.unwrap();
    }

    /// Requirement 13.23, also for a distribution that was removed and installed
    /// again under its name (requirement 15.11), whose engine is another one.
    #[tokio::test]
    async fn a_delete_that_does_not_reach_the_engine_leaves_the_service() {
        let (mut bench, wsl) = bench("w-again").await;
        applied(&bench, &wsl_file(DATA)).await.unwrap();
        let second = FakeEngine::start().await;
        bench.engines.besides.push((wsl_place("Ubuntu"), second.address()));
        for on in [true, false] {
            for purge in [false, true] {
                wsl.turn("Ubuntu", on);
                let failure = deleted(&bench, purge).await.unwrap_err();
                assert_eq!(failure.code, "conflict");
                says(&failure.message, &["is another one", "nothing was removed", "vm delete --forget --profile web"]);
                assert_eq!(!on, warnings(&failure.details.unwrap_or_default()).contains(STARTED));
                assert!(bench.store.service("web").unwrap().is_registered().unwrap(), "on={on}: {}", failure.message);
            }
        }
        assert!(second.snapshot().containers.is_empty() && data(&bench.engine, &bench).is_some());
    }
    #[tokio::test]
    async fn a_delete_that_is_cancelled_while_the_distribution_starts_leaves_the_service() {
        let (bench, wsl) = bench("w-cancelled").await;
        applied(&bench, &wsl_file(DATA)).await.unwrap();
        wsl.turn("Ubuntu", false);
        bench.engine.off(false);
        let (context, cancel) = (bench.context("web"), CancellationToken::new());
        let (ended, ()) = tokio::join!(commands::delete(&context, &bench.openers, false, &cancel), async {
            // It waits for the engine since.
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.cancel();
        });
        let failure = ended.unwrap_err();
        assert_eq!(failure.code, "cancelled");
        says(&failure.message, &["nothing was removed", STARTED]);
        bench.engine.on();
        commands::start(&context, &bench.openers, &CancellationToken::new()).await.unwrap();
    }
    /// Deleted with its volume kept; then the distribution goes, and the volume with
    /// it.
    #[tokio::test]
    async fn data_that_went_with_their_distribution_are_not_said_to_stay() {
        let (mut bench, wsl) = bench("w-went").await;
        let second = FakeEngine::start().await;
        second.image("app", FakeImage::default());
        applied(&bench, &wsl_file(DATA)).await.unwrap();
        deleted(&bench, false).await.unwrap();
        wsl.remove("Ubuntu");
        bench.engine.off(true);
        bench.engines.besides.push((Place::Pipe("docker_engine".into()), second.address()));
        let answer = applied(&bench, &file(DATA)).await.unwrap();
        says(&warnings(&answer), &["the data of service web are gone with the distribution of ", "Ubuntu"]);
        assert!(!warnings(&answer).contains("stays in"), "{answer}");
    }
    /// The distribution has another name and its engine another ID.
    #[tokio::test]
    async fn a_service_that_uses_the_volume_it_found_is_not_said_to_begin_without_data() {
        let (bench, wsl) = bench("w-found").await;
        applied(&bench, &wsl_file(DATA)).await.unwrap();
        deleted(&bench, false).await.unwrap();
        wsl.remove("Ubuntu");
        wsl.install("Moved");
        bench.engine.info("ID", "another".into());
        let answer = applied(&bench, &wsl_file(DATA).replace("profile: ubuntu", "profile: Moved")).await.unwrap();
        says(&warnings(&answer), &["its contents are used", "are gone with the distribution of ", "is not known"]);
        assert!(!warnings(&answer).contains("begins without them"), "{answer}");
    }
    #[tokio::test]
    async fn data_may_stay_where_wsl_does_not_tell() {
        let (mut bench, wsl) = bench("w-unknown").await;
        let second = FakeEngine::start().await;
        second.image("app", FakeImage::default());
        applied(&bench, &wsl_file(DATA)).await.unwrap();
        deleted(&bench, false).await.unwrap();
        wsl.fails(true);
        bench.engines.besides.push((Place::Pipe("docker_engine".into()), second.address()));
        let answer = applied(&bench, &file(DATA)).await.unwrap();
        says(&warnings(&answer), &[&volume(&bench), "may be in ", "Wsl/0x80070422"]);
    }

    /// Requirement 13.17. `wsl --export` and `wsl --import` copy the engine with its
    /// ID and the data of that day.
    #[tokio::test]
    async fn a_copy_of_a_distribution_is_another_engine() {
        let (mut bench, wsl) = bench("w-copy").await;
        let second = FakeEngine::start().await;
        second.image("app", FakeImage::default());
        for one in [&bench.engine, &second] {
            one.info("ID", json!("0d5a7e52-0000-4000-8000-000000000001"));
        }
        started(&bench, &wsl_file(DATA)).await.unwrap();
        bench.stop("web").await.unwrap();
        wsl.install("Copy");
        bench.engines.besides.push((wsl_place("Copy"), second.address()));
        let copy = wsl_file(DATA).replace("profile: ubuntu", "profile: Copy");
        for dry_run in [true, false] {
            wsl.turn("Copy", true);
            let failure = asked(&bench, Request { dry_run, ..request(&copy) }).await.unwrap_err();
            assert_eq!(failure.code, "conflict");
            says(&failure.message, &["in the distribution Ubuntu and not on", "in the distribution Copy", "its data is there"]);
        }
        assert_eq!(bench.store.service("web").unwrap().holdings().unwrap().unwrap().place, wsl_place("Ubuntu"));

        // As for every other engine: after a delete, and the volume is told.
        deleted(&bench, false).await.unwrap();
        let answer = applied(&bench, &copy).await.unwrap();
        says(&warnings(&answer), &["was not moved", &volume(&bench), "in the distribution Ubuntu"]);
        assert!(data(&bench.engine, &bench).is_some() && second.snapshot().volumes.contains_key(&volume(&bench)));
        assert_eq!(bench.store.service("web").unwrap().holdings().unwrap().unwrap().place, wsl_place("Copy"));
    }
    #[tokio::test]
    async fn a_distribution_that_was_imported_under_another_name_has_its_services() {
        let (bench, wsl) = bench("w-renamed").await;
        applied(&bench, &wsl_file(DATA)).await.unwrap();
        wsl.remove("Ubuntu");
        wsl.install("Moved");
        let answer = applied(&bench, &wsl_file(DATA).replace("profile: ubuntu", "profile: Moved")).await.unwrap();
        assert!(!warnings(&answer).contains("data"), "{answer}");
        assert_eq!(bench.store.service("web").unwrap().holdings().unwrap().unwrap().place, wsl_place("Moved"));
        assert_eq!(containers(&bench).len(), 1);
    }

    /// Requirement 15.11.
    #[tokio::test]
    async fn a_reset_that_fails_at_its_first_look_tells_what_it_started() {
        let (bench, wsl) = bench("w-reset").await;
        started(&bench, &wsl_file(DATA)).await.unwrap();
        bench.stop("web").await.unwrap();
        wsl.turn("Ubuntu", false);
        bench.engine.fail("GET /images/", 1, When::Before, How::Status(500, "server error"));
        let failure = reset(&bench).await.unwrap_err();
        says(&failure.message, &["server error"]);
        says(&warnings(&failure.details.unwrap()), &[STARTED]);
        assert!(!runs(&bench));
    }
    #[tokio::test]
    async fn a_registration_that_is_cancelled_tells_what_it_started() {
        let (bench, wsl) = bench("w-stopped").await;
        wsl.turn("Ubuntu", false);
        bench.engine.off(false);
        let (context, cancel) = (bench.context("web"), CancellationToken::new());
        let file = wsl_file(DATA);
        let (ended, ()) = tokio::join!(apply(&context, &bench.openers, request(&file), &cancel, None), async {
            until("it waits for the engine", async || is_on(&bench, "Ubuntu").await).await;
            cancel.cancel();
        });
        let failure = ended.unwrap_err();
        assert_eq!((failure.code.as_str(), failure.message.as_str()), ("cancelled", "cancelled, and the service was not changed"));
        says(&warnings(&failure.details.unwrap()), &[STARTED]);
    }

    /// Requirement 15.11 holds for one that was removed. One that was renamed, or
    /// imported under another name, has everything still, and WSL tells no more than
    /// the names.
    #[tokio::test]
    async fn a_distribution_that_may_have_another_name_is_not_said_to_be_gone_with_its_data() {
        for purge in [true, false] {
            let (bench, wsl) = bench(&format!("w-named-anew-{purge}")).await;
            started(&bench, &wsl_file(DATA)).await.unwrap();
            bench.stop("web").await.unwrap();
            wsl.remove("Ubuntu");
            wsl.install("Moved");
            let failure = reset(&bench).await.unwrap_err();
            says(&failure.message, &["unless", "Moved", "image.profile"]);
            let answer = deleted(&bench, purge).await.unwrap();
            says(&warnings(&answer), &["unless", "Moved", "image.profile"]);
            assert_eq!((&answer["deleted"], &answer["purged"]), (&json!(true), &if purge { json!(false) } else { Value::Null }));
            assert!(!is_on(&bench, "Moved").await, "nobody was asked");
            // It is as the answer says.
            started(&bench, &wsl_file(DATA).replace("profile: ubuntu", "profile: Moved")).await.unwrap();
            let own = containers(&bench).into_iter().filter(|name| name.contains(".service.")).count();
            assert_eq!((data(&bench.engine, &bench).unwrap().len(), own), (2, 1));
        }
    }
    /// The next `vm apply` takes the data volume, but makes a container of its own.
    #[tokio::test]
    async fn a_delete_says_which_files_the_next_apply_in_a_renamed_distribution_removes() {
        for lines in ["", DATA] {
            let (bench, wsl) = bench(&format!("w-renamed-{}", lines.len())).await;
            started(&bench, &wsl_file(lines)).await.unwrap();
            bench.stop("web").await.unwrap();
            let before = containers(&bench);
            wsl.remove("Ubuntu");
            wsl.install("Moved");
            let told = warnings(&deleted(&bench, false).await.unwrap());
            assert!(!told.contains("goes on with them"), "{told}");
            says(&told, &["old container", "removes it with the files that are only in it"]);
            assert_eq!(told.contains("goes on with the data volume"), lines == DATA, "{told}");
            // It is as the answer says.
            assert_eq!(containers(&bench), before);
            applied(&bench, &wsl_file(lines).replace("profile: ubuntu", "profile: Moved")).await.unwrap();
            assert!(!containers(&bench).contains(&before[0]), "{before:?}");
            assert_eq!(data(&bench.engine, &bench).map(|lines| lines.len()), (lines == DATA).then_some(1));
        }
    }
    /// The service was moved to a copy of its distribution, and the copy goes: the
    /// first one has the data of before the move.
    #[tokio::test]
    async fn the_data_of_the_first_distribution_are_told_when_its_copy_is_gone() {
        for is_deleted in [false, true] {
            let (mut bench, wsl) = bench(&format!("w-back-{is_deleted}")).await;
            let second = FakeEngine::start().await;
            second.image("app", FakeImage::default());
            for one in [&bench.engine, &second] {
                one.info("ID", json!("0d5a7e52-0000-4000-8000-000000000001"));
            }
            started(&bench, &wsl_file(DATA)).await.unwrap();
            bench.stop("web").await.unwrap();
            // `wsl --import` copies the volume with its labels.
            let name = volume(&bench);
            let labels = bench.engines.engine(&wsl_place("Ubuntu")).unwrap().volume(&name).await.unwrap().unwrap();
            wsl.install("Copy");
            wsl.turn("Copy", true);
            bench.engines.besides.push((wsl_place("Copy"), second.address()));
            let there = bench.engines.engine(&wsl_place("Copy")).unwrap();
            there.create_volume(&name, labels.into_iter().collect()).await.unwrap();
            deleted(&bench, false).await.unwrap();
            applied(&bench, &wsl_file(DATA).replace("profile: ubuntu", "profile: Copy")).await.unwrap();
            if is_deleted {
                deleted(&bench, false).await.unwrap();
            }
            wsl.remove("Copy");
            for dry_run in [true, false] {
                let answer = asked(&bench, Request { dry_run, ..request(&wsl_file(DATA)) }).await.unwrap();
                says(&warnings(&answer), &["the distribution Copy", "is gone", "what was written in the distribution Copy"]);
            }
            let answer = applied(&bench, &wsl_file(DATA)).await.unwrap();
            assert!(!warnings(&answer).contains("Copy"), "once: {answer}");
        }
    }
    /// Deleted with its volume kept; then the distribution is removed and installed
    /// again under its name.
    #[tokio::test]
    async fn data_of_a_distribution_that_was_installed_again_are_not_said_to_stay() {
        let (mut bench, wsl) = bench("w-anew").await;
        let second = FakeEngine::start().await;
        second.image("app", FakeImage::default());
        applied(&bench, &wsl_file(DATA)).await.unwrap();
        deleted(&bench, false).await.unwrap();
        wsl.remove("Ubuntu");
        wsl.install("Ubuntu");
        bench.engines.besides.push((wsl_place("Ubuntu"), second.address()));
        let answer = applied(&bench, &wsl_file(DATA)).await.unwrap();
        says(&warnings(&answer), &["in the distribution Ubuntu is another engine than before"]);
        assert!(!warnings(&answer).contains("stays in"), "{answer}");
    }
}
