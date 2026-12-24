//! The `vm` commands of a service on Linux and Windows, from a request of this
//! product to the answer in the members of macOS. Runs in the process of the
//! CLI or TUI. The order of locks inside a start or an end is `switch`'s.
use super::{
    address::Openers,
    admission, apply,
    engine::Engines,
    mesh::Mesh,
    objects, output,
    policy::{self, Definition, Error, Host, TEXT_CAP},
    store::{LockName, Record, Replacement, Store},
    switch::{self, Purpose},
    wake::{self, Context},
};
use crate::{
    model::{Failure, Request, Result},
    stream::Events,
};
use serde_json::{Value, json};
use std::{io::Read, sync::Arc, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The seam of `platform::call_control` and `platform::call`: one request for
/// a service, or of `vm list` and `vm schema`. They pass the default of both;
/// a test its fake engine and its own opener.
pub async fn dispatch(
    engines: &Engines,
    openers: &Openers,
    request: &Request,
    cancel: &CancellationToken,
    events: Option<Events>,
) -> Result<Value> {
    if request.operation() == "vm schema" {
        return schema(HOST);
    }
    answer(Arc::new(Store::open()?), engines, openers, request, cancel, events).await
}
const HOST: Host = if cfg!(windows) { Host::Windows } else { Host::Posix };

async fn answer(
    store: Arc<Store>,
    engines: &Engines,
    openers: &Openers,
    request: &Request,
    cancel: &CancellationToken,
    events: Option<Events>,
) -> Result<Value> {
    let until = Instant::now() + Duration::from_secs(request.timeout);
    if !request.mutates() {
        // Safe to drop, and whoever asks drops it at the end of the time.
        return obey(store, engines, openers, request, until, cancel, events).await;
    }
    // Never dropped: it has to put back what it began.
    let ended = cancel.child_token();
    let work = obey(store, engines, openers, request, until, &ended, events);
    tokio::pin!(work);
    tokio::select! {
        answer = &mut work => return answer,
        () = tokio::time::sleep_until(until) => ended.cancel(),
    }
    work.await.map_err(|failure| match failure.code.as_str() {
        "cancelled" if !cancel.is_cancelled() => {
            Failure { message: format!("not finished within {} s", request.timeout), ..Failure::new("timeout", "") }
        }
        _ => failure,
    })
}
async fn obey(
    store: Arc<Store>,
    engines: &Engines,
    openers: &Openers,
    request: &Request,
    until: Instant,
    cancel: &CancellationToken,
    events: Option<Events>,
) -> Result<Value> {
    let operation = request.operation();
    if operation == "vm list" {
        return super::view::list(&store, engines, openers).await;
    }
    let context = |name: &str| {
        store.service(name)?;
        let mesh = Mesh::Sockets(store.clone());
        Ok(Context { store: store.clone(), engines: engines.clone(), mesh, name: name.to_owned(), making: Default::default() })
    };
    if operation == "vm apply" {
        let (request, name) = registration(request, until)?;
        return apply::apply(&context(&name)?, openers, request, cancel, events.as_ref()).await;
    }
    let name = request.profile.as_deref().ok_or_else(|| Failure::new("invalidRequest", "--profile is required"))?;
    let context = context(name)?;
    let service = context.service();
    // `vm delete` ends its own work of an earlier time, and nothing else comes
    // near a service that is not there: it would leave records of one.
    let there = if operation == "vm delete" { service.dir().is_dir() } else { service.is_registered()? };
    if !there {
        return Err(switch::missing(name));
    }
    if request.cpu.or(request.memory).or(request.disk).is_some() {
        let message = format!("service {name} takes its resources from its definition; change it with vm apply");
        return Err(Failure::new("operationFailed", message));
    }
    match operation.as_str() {
        "vm status" => super::view::status(&context, openers, None).await,
        "vm start" => start(&context, openers, cancel).await,
        "vm stop" => stop(&context, openers, cancel).await,
        "vm reset" => reset(&context, openers, cancel).await,
        "vm delete" => delete(&context, openers, request.purge, cancel).await,
        "vm logs" => {
            let logs = service.dir().join("logs");
            let (lines, truncated) = output::tail(&logs, request.tail as usize)
                .map_err(|error| Failure::new("operationFailed", format!("cannot read {}: {error}", logs.display())))?;
            Ok(json!({"profile": name, "lines": lines, "truncated": truncated}))
        }
        _ => Err(Failure::new("unsupportedOperation", format!("{operation} is not for a service in a container engine"))),
    }
}
/// The definition file of `vm apply` and the service that it names.
fn registration(request: &Request, until: Instant) -> Result<(apply::Request, String)> {
    let invalid = |why: String| Failure::new("invalidRequest", why);
    let file = request.file.as_deref().ok_or_else(|| invalid("--file is required".into()))?;
    let unreadable = |error: std::io::Error| invalid(format!("cannot read {file}: {error}"));
    // `context` is relative to the folder of the file itself, not of a link.
    let path = std::fs::canonicalize(file).map_err(unreadable)?;
    let mut definition = Vec::new();
    let opened = std::fs::File::open(&path).map_err(unreadable)?;
    opened.take(TEXT_CAP as u64 + 1).read_to_end(&mut definition).map_err(unreadable)?;
    if definition.len() > TEXT_CAP {
        return Err(invalid(format!("{file} has more than {TEXT_CAP} bytes")));
    }
    let name = match Definition::parse(HOST, &definition) {
        Ok(definition) => definition.name().to_owned(),
        Err(Error::Invalid(why) | Error::NotStorable(why)) => return Err(invalid(format!("{file}: {why}"))),
        Err(Error::NoMemory) => return Err(Failure::new("operationFailed", "out of memory")),
    };
    if request.profile.as_ref().is_some_and(|profile| *profile != name) {
        return Err(invalid(format!("{file} is the definition of service {name}, and --profile names another one")));
    }
    let folder = path.parent().unwrap_or(&path).to_owned();
    Ok((apply::Request { definition, folder, dry_run: request.dry_run, start: request.start, until }, name))
}

pub async fn start(context: &Context, openers: &Openers, cancel: &CancellationToken) -> Result<Value> {
    let settings = admission::settings()?;
    let started = switch::bring_up(context, openers, Purpose::Start, &settings, cancel).await;
    settled(context, cancel).await;
    super::view::status(context, openers, Some(&started?)).await
}
/// After a start, also a failed one: a replacement that was left is over when
/// its version has answered since, by this start or by a connection. The lock
/// can be another registration's for minutes; what fails is left to the next
/// command. While a `vm apply --start` runs, the record is that command's.
async fn settled(context: &Context, cancel: &CancellationToken) {
    let service = context.service();
    let work = async {
        if service.read::<Replacement>(Record::Replacement)?.is_none() || service.is_being_replaced()? {
            return Ok(());
        }
        let _registration = context.store.lock(LockName::Registration, Duration::from_secs(60), cancel).await?;
        if service.settle()?.is_none() {
            objects::sweep(&wake::reach(context).await?.0, service).await?;
        }
        Result::Ok(())
    };
    if let Err(failure) = work.await {
        crate::query_process::report(failure.message);
    }
}

/// The wish first, so that a replacement and a waiting `vm start` see it. When
/// it cannot be written, the service is stopped all the same. An engine that is
/// not reached, or another one: a failure with nothing removed (requirement
/// 13.23), and the address is closed.
pub async fn stop(context: &Context, openers: &Openers, cancel: &CancellationToken) -> Result<Value> {
    let service = context.service();
    if let Err(failure) = switch::note(service, "vm stop", "stopping") {
        crate::query_process::report(failure.message);
    }
    let off = match switch::end(context, openers, cancel).await {
        Ok(_lifecycle) => switch::note(service, "vm stop", "stopped").map_err(|failure| {
            let message =
                format!("service {} is stopped, but its operation record was not written: {}", context.name, failure.message);
            Failure { message, ..failure }
        }),
        Err(failure) => Err(failure),
    };
    switch::ended(service, &off);
    off?;
    super::view::status(context, openers, None).await
}
/// In this order: registration lock, `Service::settle` (a record that it leaves
/// is a `conflict`), the image is there, the wish, `switch::end`, a new number,
/// `objects::sweep`, a new container. The number changes before anything is
/// removed, so that no crash brings the old contents back. Stays stopped.
pub async fn reset(context: &Context, _openers: &Openers, _cancel: &CancellationToken) -> Result<Value> {
    Err(not_yet("vm reset", context))
}
/// Refused while another service names this one in `connects`. In this order:
/// registration lock, the wish, `switch::end`, the marker of a deleted service,
/// containers, network and tags, the records. The volume and
/// service-engine.json stay; `purge` removes them last. Repeatable.
pub async fn delete(
    context: &Context,
    _openers: &Openers,
    _purge: bool,
    _cancel: &CancellationToken,
) -> Result<Value> {
    Err(not_yet("vm delete", context))
}
/// For a command without a body, which must not begin what it cannot end.
fn not_yet(operation: &str, context: &Context) -> Failure {
    Failure::new("unsupportedOperation", format!("{operation} of service {} is not in this build", context.name))
}
pub fn schema(host: Host) -> Result<Value> {
    let failed = |why: String| Failure::new("operationFailed", why);
    let text = policy::schema(host).map_err(|error| failed(format!("{error:?}")))?;
    serde_json::from_slice(text.as_bytes()).map_err(|error| failed(format!("the schema is no JSON: {error}")))
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        super::{
            address::Opener,
            store::{Holdings, Kind, TestHome},
            systemd::tests::Fake,
            wake::bench::{Bench, client},
        },
        *,
    };

    fn request(words: &str) -> Request {
        Request {
            words: words.split(' ').map(str::to_owned).collect(),
            profile: Some("web".into()),
            yes: true,
            timeout: 600,
            tail: 200,
            ..Request::default()
        }
    }
    async fn told(store: &Arc<Store>, openers: &Openers, request: &Request) -> Result<Value> {
        answer(store.clone(), &Engines::default(), openers, request, &CancellationToken::new(), None).await
    }

    #[tokio::test]
    async fn the_schema_needs_no_home_and_a_list_without_services_makes_none() {
        let (engines, openers, cancel) = (Engines::default(), Openers::default(), CancellationToken::new());
        let schema = dispatch(&engines, &openers, &request("vm schema"), &cancel, None).await.unwrap();
        assert!(schema["schema"].is_object() && schema["example"]["definition"].is_string(), "{schema}");
        let home = TestHome::new("none");
        assert_eq!(told(&home.store, &openers, &request("vm list")).await.unwrap(), json!([]));
        assert!(!home.store.root.exists());
    }

    #[tokio::test]
    async fn no_command_comes_near_a_service_that_is_not_there() {
        let home = TestHome::new("missing");
        let openers = Openers::default();
        for words in ["vm start", "vm stop", "vm status", "vm logs", "vm reset", "vm delete"] {
            let failure = told(&home.store, &openers, &request(words)).await.unwrap_err();
            assert_eq!((failure.code.as_str(), home.store.root.exists()), ("notFound", false), "{words}");
            let name = Request { profile: Some("../x".into()), ..request(words) };
            assert_eq!(told(&home.store, &openers, &name).await.unwrap_err().code, "invalidRequest", "{words}");
        }
        home.add("web", TestHome::CONFIG);
        let service = home.store.service("web").unwrap();
        for words in ["vm reset", "vm delete", "vm env"] {
            let failure = told(&home.store, &openers, &request(words)).await.unwrap_err();
            assert_eq!(failure.code, "unsupportedOperation", "{words}");
        }
        let sized = Request { memory: Some(4), ..request("vm start") };
        assert!(told(&home.store, &openers, &sized).await.unwrap_err().message.contains("vm apply"));
        service.set_deleted(true).unwrap();
        assert_eq!(told(&home.store, &openers, &request("vm stop")).await.unwrap_err().code, "notFound");
        // It has work to finish there.
        assert_eq!(told(&home.store, &openers, &request("vm delete")).await.unwrap_err().code, "unsupportedOperation");
    }

    #[tokio::test]
    async fn a_stop_that_has_nothing_to_stop_succeeds_and_is_recorded() {
        let home = TestHome::new("stop");
        home.store.service("web").unwrap().set_config(TestHome::CONFIG).unwrap();
        for _ in 0..2 {
            let row = told(&home.store, &Openers::default(), &request("vm stop")).await.unwrap();
            assert_eq!((&row["state"], &row["lastOperation"]["status"]), (&json!("stopped"), &json!("completed")));
        }
        assert!(home.store.service("web").unwrap().operation().stopped_ms.is_some());
    }

    /// Requirements 5.9 and 13.23: the address is closed, and what cannot be
    /// confirmed is a failure.
    #[tokio::test]
    async fn a_stop_after_the_home_has_changed_closes_the_address_and_fails() {
        let fake = Fake::new("stophome", TestHome::CONFIG);
        fake.open().await.unwrap();
        let store = &fake.home.store;
        let there = fake.web().recorded().unwrap().unwrap();
        let elsewhere = Holdings { home: "00ff".into(), opener: Some(Kind::Systemd), ..there };
        fake.web().set_first_holdings(&elsewhere).unwrap();
        for file in fake.files() {
            let path = |home: &str| fake.home.path.join(file.replace("hamn-H-", &format!("hamn-{home}-")));
            std::fs::rename(path(&store.home.to_string()), path("00ff")).unwrap();
        }
        let openers = Openers { instead: Some(Opener::Systemd(fake.manager.clone())) };
        let failure = told(store, &openers, &request("vm stop")).await.unwrap_err();
        assert_eq!(failure.code, "recordInvalid", "{}", failure.message);
        assert!(!fake.is_open() && fake.files().is_empty());
        assert_eq!(fake.web().operation().status, "failed");
    }

    /// A disk that is full keeps no service on.
    #[tokio::test]
    async fn a_stop_that_cannot_be_recorded_is_a_stop() {
        let (bench, web) = Bench::on("c-record").await;
        let service = bench.store.service("web").unwrap();
        let record = service.dir().join("operation.json");
        std::fs::remove_file(&record).unwrap();
        std::fs::create_dir(&record).unwrap();
        let failure = bench.stop("web").await.unwrap_err();
        assert_eq!(failure.code, "operationFailed");
        assert!(failure.message.starts_with("service web is stopped, but"), "{}", failure.message);
        assert!(client(web).await.is_err() && bench.report("web").await.is_none());
        assert_eq!((bench.busy(), bench.promised("web")), (Vec::new(), false));
    }

    #[tokio::test]
    async fn a_command_ends_with_its_time_or_with_its_user() {
        let home = TestHome::new("time");
        home.store.service("web").unwrap().set_config(TestHome::CONFIG).unwrap();
        let _held = home.store.try_lock(LockName::Lifecycle("web".into())).unwrap().unwrap();
        let short = Request { timeout: 1, ..request("vm stop") };
        let failure = told(&home.store, &Openers::default(), &short).await.unwrap_err();
        assert_eq!((failure.code.as_str(), failure.message.as_str()), ("timeout", "not finished within 1 s"));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let (engines, openers, request) = (Engines::default(), Openers::default(), request("vm stop"));
        let stopped = answer(home.store.clone(), &engines, &openers, &request, &cancel, None).await;
        assert_eq!(stopped.unwrap_err().code, "cancelled");
        assert_eq!(home.store.service("web").unwrap().operation().status, "cancelled");
    }

    #[test]
    fn a_definition_file_is_read_once_and_names_its_service() {
        let home = TestHome::new("file");
        let (folder, link) = (home.path.join("app"), home.path.join("link.yaml"));
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("web.yaml");
        let text = "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: web}\nspec:\n  image: {profile: default, \
            reference: nginx}\n  port: 80\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n";
        std::fs::write(&file, text).unwrap();
        std::os::unix::fs::symlink(&file, &link).unwrap();
        let read = |path: &std::path::Path, profile: Option<&str>| {
            let file = Some(path.to_str().unwrap().to_owned());
            let request = Request { file, start: true, profile: profile.map(str::to_owned), ..request("vm apply") };
            registration(&request, Instant::now())
        };
        for profile in [None, Some("web")] {
            let (request, name) = read(&link, profile).unwrap();
            assert_eq!((name.as_str(), request.folder.as_path()), ("web", folder.as_path()));
            assert!(request.definition == text.as_bytes() && request.start && !request.dry_run);
        }
        let refused = |path: &std::path::Path, profile| read(path, profile).err().expect("a refusal");
        assert!(refused(&file, Some("db")).message.contains("service web"));
        assert_eq!(refused(&home.path.join("none"), None).code, "invalidRequest");
        assert_eq!(refused(&folder, None).code, "invalidRequest");
        std::fs::write(&file, "kind: x").unwrap();
        assert_eq!(refused(&file, None).code, "invalidRequest");
        // The longest is read, and one byte more is not.
        std::fs::write(&file, format!("{text}#{}", "x".repeat(TEXT_CAP - text.len() - 1))).unwrap();
        assert_eq!(read(&file, None).unwrap().0.definition.len(), TEXT_CAP);
        std::fs::write(&file, format!("{text}#{}", "x".repeat(TEXT_CAP - text.len()))).unwrap();
        assert!(refused(&file, None).message.contains("65536"));
    }
}
