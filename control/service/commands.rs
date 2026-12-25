//! The `vm` commands of a service on Linux and Windows, from a request of this
//! product to the answer in the members of macOS. Runs in the process of the
//! CLI or TUI. The order of locks inside a start or an end is `switch`'s.
use super::{
    address::Openers,
    admission, apply, distributions,
    engine::{Engine, Engines, Reach},
    mesh::Mesh,
    objects, output,
    policy::{
        self, Definition, Error, Host, TEXT_CAP,
        identity::{Number, Object},
        system::System,
    },
    replace,
    spec::{Spec, secrets},
    store::{Holdings, LockName, Place, Record, Replacement, Service, Store},
    switch::{self, Purpose},
    wake::{self, Context},
    wsl,
};
use crate::{
    build_text::patterns,
    model::{Failure, Request, Result},
    stream::Events,
};
use serde_json::{Value, json};
use std::{collections::BTreeSet, io::Read, sync::Arc, time::Duration};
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
    // macOS has no code of its own for a start that a stop ended.
    let told = |answer: Result<Value>| {
        answer.map_err(|failure| if failure.code == "stopped" { Failure { code: "operationFailed".into(), ..failure } } else { failure })
    };
    if !request.mutates() {
        // Safe to drop, and whoever asks drops it at the end of the time.
        return obey(store, engines, openers, request, until, cancel, events).await;
    }
    // Never dropped: it has to put back what it began.
    let ended = cancel.child_token();
    let work = obey(store, engines, openers, request, until, &ended, events);
    tokio::pin!(work);
    tokio::select! {
        answer = &mut work => return told(answer),
        () = tokio::time::sleep_until(until) => ended.cancel(),
    }
    told(work.await).map_err(|failure| match failure.code.as_str() {
        "cancelled" if !cancel.is_cancelled() => {
            let message = format!("not finished within {} s; {}", request.timeout, failure.message);
            Failure { code: "timeout".into(), message, ..failure }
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
        let (request, name) = registration(request, until).map_err(|failure| apply::at("definition", failure))?;
        let admitted = distributions::admits(&engines.windows, &store, &name).await;
        admitted.map_err(|failure| apply::at("definition", failure))?;
        return apply::apply(&context(&name)?, openers, request, cancel, events.as_ref()).await;
    }
    let name = request.profile.as_deref().ok_or_else(|| Failure::new("invalidRequest", "--profile is required"))?;
    let context = context(name)?;
    let service = context.service();
    // `vm delete` ends its own work of an earlier time, and nothing else comes
    // near a service that is not there: it would leave records of one.
    let there = if operation == "vm delete" { service.dir().is_dir() } else { service.is_registered()? };
    if !there {
        return match operation.as_str() {
            "vm delete" if request.purge => absent(&context).await,
            "vm reset" | "vm start" if service.is_deleted()? => Err(Failure::new(
                "notFound",
                format!("service {name} is deleted; vm apply with its definition brings it back, with its data volume"),
            )),
            _ => Err(switch::missing(name)),
        };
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
        "vm delete" if request.forget => forget(&context, openers, cancel).await,
        "vm delete" => delete(&context, openers, request.purge, cancel).await,
        "vm logs" => logs(service, request.tail as usize),
        _ => Err(Failure::new("unsupportedOperation", format!("{operation} is not for a service in a container engine"))),
    }
}
/// Without the values of `secretEnv` (requirement 12.13), so that they have to be
/// known.
fn logs(service: Service<'_>, lines: usize) -> Result<Value> {
    let logs = service.dir().join("logs");
    let failed = |why: String| Failure::new("operationFailed", why);
    let definition = service.definition().and_then(|definition| definition.ok_or_else(|| switch::missing(service.name)));
    let definition = definition.map_err(|failure| {
        failed(format!("cannot tell what is a secret in {}, which is therefore not shown: {}", logs.display(), failure.message))
    })?;
    let (lines, truncated) = output::tail(&logs, lines, &patterns(secrets(&definition)))
        .map_err(|error| failed(format!("cannot read {}: {error}", logs.display())))?;
    Ok(json!({"profile": service.name, "lines": lines, "truncated": truncated}))
}
/// The definition file of `vm apply` and the service that it names.
fn registration(request: &Request, until: Instant) -> Result<(apply::Request, String)> {
    let invalid = |why: String| Failure::new("invalidRequest", why);
    let file = request.file.as_deref().ok_or_else(|| invalid("--file is required".into()))?;
    let unreadable = |error: std::io::Error| invalid(format!("cannot read {file}: {error}"));
    // `context` is relative to the folder of this name, also when it is a link to
    // the file.
    let path = std::path::absolute(file).map_err(unreadable)?;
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
    // The form of a resolved path there takes no `/` and no `..` after it.
    let folder = if cfg!(windows) { wsl::plain(&folder).map_or(folder, Into::into) } else { folder };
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
        // The next registration sweeps as well.
        if service.settle()?.is_none() && !wake::distribution_is_off(context).await {
            objects::sweep(&wake::reach(context).await?.0, service).await?.into_iter().for_each(crate::query_process::report);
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
/// A new container in place of the present one; the volume stays, and so does
/// the service, stopped. An image or a volume that is missing is told before
/// anything stops. The number changes before anything is removed, so that no
/// crash brings the old contents back.
pub async fn reset(context: &Context, openers: &Openers, cancel: &CancellationToken) -> Result<Value> {
    let service = context.service();
    let _registration = context.store.lock(LockName::Registration, Duration::from_secs(60), cancel).await?;
    if service.settle()?.is_some() {
        return Err(Failure::new(
            "conflict",
            format!("a replacement of service {0} was interrupted; use vm start --profile {0} or vm apply first", context.name),
        ));
    }
    let present = service.spec()?.ok_or_else(|| switch::missing(&context.name))?;
    let mut left = Vec::new();
    let is_on = async {
        let Some(Holdings { place, .. }) = service.holdings()? else { return Ok(()) };
        if context.engines.windows.is_gone(&place).await? {
            let again = format!("use vm delete --profile {}, and then vm apply to begin again", context.name);
            return Err(Failure::new("notFound", format!("{}; {again}", gone(context, &place))));
        }
        left.extend(wake::turned_on(&context.engines, &place, cancel).await?);
        Result::Ok(())
    }
    .await;
    if let Err(failure) = &is_on
        && failure.code == "cancelled"
    {
        return Err(failure.clone());
    }
    // One that is not reached is told with the address closed.
    if is_on.is_ok()
        && let Ok((engine, _)) = wake::reach(context).await
    {
        can_be_made(&engine, service, &present).await?;
    }
    switch::note(service, "vm reset", "stopping")?;
    let done = async {
        let _lifecycle = switch::end(context, openers, cancel).await?;
        is_on?;
        let made = made_anew(context, &present, &mut left, cancel).await;
        // The lock is not given back before: a probe has the name of the next one.
        let _ = tokio::time::timeout(Duration::from_secs(20), wake::made(context)).await;
        made
    }
    .await;
    switch::ended(service, &done);
    if let Err(failure) = done {
        left.into_iter().for_each(crate::query_process::report);
        return Err(failure);
    }
    let mut row = super::view::status(context, openers, None).await?;
    apply::warn(&mut row, left);
    Ok(row)
}
/// Requirement 15.11.
fn gone(context: &Context, place: &Place) -> String {
    let place = Reach::Place(place.clone());
    format!("{place} is gone with its distribution, and so are the container and the data of service {}", context.name)
}
/// Lifecycle lock held and nothing on. `left`: as from `objects::sweep`.
async fn made_anew(
    context: &Context,
    present: &Spec,
    left: &mut Vec<String>,
    cancel: &CancellationToken,
) -> Result<()> {
    let service = context.service();
    let site = wake::site(context).await?;
    can_be_made(&site.engine, service, present).await?;
    if cancel.is_cancelled() {
        return Err(Failure::new("cancelled", "the service is stopped, and its container is the same"));
    }
    let number = Number::random(wake::random()?);
    let text = {
        let mut definition = service.definition()?.ok_or_else(|| switch::missing(&context.name))?;
        definition.set(apply::field("stored.rootDisk"), &number.root_disk()).map_err(wake::not_valid)?;
        replace::text(&definition)?
    };
    service.set_config(&text)?;
    let made = async {
        switch::note(service, "vm reset", "root-disk-replaced")?;
        left.extend(objects::sweep(&site.engine, service).await?);
        objects::create(&site, service, &Spec { number, ..present.clone() }).await
    };
    made.await.map(drop).map_err(|failure| {
        let left = "the contents outside the data volume are given up, and the next vm start makes a new container";
        Failure { message: format!("{}; {left}", failure.message), ..failure }
    })
}
/// What a new container of the present definition needs.
async fn can_be_made(engine: &Engine, service: Service<'_>, spec: &Spec) -> Result<()> {
    let image = engine.image(&spec.image_id).await.map_err(|fault| fault.failure("find the image"))?;
    if image.is_none() {
        return Err(Failure::new(
            "operationFailed",
            format!(
                "the image {} of service {} is gone, so that no new container can be made, and the present one stays; vm apply brings an image",
                spec.image_id, service.name
            ),
        ));
    }
    objects::has_data(engine, service, spec).await
}
/// Refused while another service names this one in `connects`. The volume and
/// service-engine.json, which knows it, stay; `purge` removes the volume last,
/// and then the whole folder. Repeatable at every point.
pub async fn delete(
    context: &Context,
    openers: &Openers,
    purge: bool,
    cancel: &CancellationToken,
) -> Result<Value> {
    let service = context.service();
    let _registration = context.store.lock(LockName::Registration, Duration::from_secs(60), cancel).await?;
    // Another one was under way, and nothing of the folder may come back.
    if !service.dir().is_dir() {
        return if purge { absent(context).await } else { Ok(json!({"deleted": true})) };
    }
    is_unused(service)?;
    if purge && !is_known(service) {
        return Err(Failure::new(
            "conflict",
            format!("nothing in {} says that it is the folder of a service, and nothing was removed", service.dir().display()),
        ));
    }
    if let Err(failure) = switch::note(service, "vm delete", "stopping") {
        crate::query_process::report(failure.message);
    }
    let mut left = Vec::new();
    let done = async {
        let lifecycle = switch::end(context, openers, cancel).await.map_err(|failure| {
            let mut message = format!("{}; nothing was removed", failure.message);
            // A record that is of no use says it itself.
            if !matches!(failure.code.as_str(), "cancelled" | "recordInvalid") {
                message += &format!("; when the engine is gone for good: vm delete --forget --profile {}", context.name);
            }
            Failure { message, ..failure }
        })?;
        service.set_deleted(true)?;
        match service.holdings()? {
            Some(Holdings { place, .. }) if context.engines.windows.is_gone(&place).await? => {
                service.update_holdings(|holdings| {
                    holdings.containers.clear();
                    (holdings.network_id, holdings.volume) = (None, None);
                })?;
                left.push(gone(context, &place));
            }
            Some(Holdings { place, .. }) => {
                left.extend(wake::turned_on(&context.engines, &place, cancel).await?);
                let (engine, _) = wake::reach(context).await?;
                left.extend(objects::remove_all(&engine, service, purge).await?);
                wake::forget_helper(context, &engine).await;
            }
            None => {}
        }
        service.forget_run()?;
        if purge {
            service.remove_all()?;
        }
        Ok(lifecycle)
    }
    .await;
    switch::ended(service, &done);
    if let Err(failure) = done {
        left.into_iter().for_each(crate::query_process::report);
        return Err(failure);
    }
    let mut answer =
        if purge { json!({"deleted": true, "purged": true, "alreadyAbsent": false}) } else { json!({"deleted": true}) };
    apply::warn(&mut answer, left);
    Ok(answer)
}
/// `vm delete --purge` of a service without a folder. After a `vm delete
/// --forget` its container and its data are still in an engine, and only the one
/// that is chosen here can be asked for them. Nothing is removed there: nothing
/// records whose they are. An engine that is off is not started for this, and no
/// distribution is asked: each of them could be the one.
async fn absent(context: &Context) -> Result<Value> {
    let service = context.service();
    let distributions = match context.store.system {
        System::Linux => Ok(Vec::new()),
        System::Windows => context.engines.windows.distributions().await,
    };
    if let Some(named) = distributions.as_ref().ok().and_then(|found| wsl::namesake(service.name, found)) {
        return Err(distributions::no_service("vm delete", &named.name));
    }
    let volume = service.names().name(&Object::Volume);
    // WSL that fails is not known to be without a distribution.
    let unasked = match distributions {
        Ok(found) if found.is_empty() => None,
        Ok(found) => {
            let names: Vec<_> = found.into_iter().map(|found| found.name).collect();
            Some(format!("the distributions {} were not asked for it", names.join(", ")))
        }
        Err(failure) => Some(format!("the distributions of WSL are not known: {}", failure.message)),
    };
    let unasked = unasked.map(|why| format!("{why}; docker volume ls --filter name={volume} shows its data in a distribution that has them"));
    let looked = async {
        let place = apply::chosen(context.store.system)?;
        if context.engines.would_start(&place).await? {
            return Err(Failure::new("dockerUnreachable", format!("the Docker Engine at {place} is off")));
        }
        let commands = objects::forgotten(&context.engines.engine(&place)?, service).await?;
        Ok((place, commands))
    };
    match looked.await {
        Ok((place, commands)) if commands.is_empty() => {
            let mut answer = json!({"deleted": true, "purged": unasked.is_none(), "alreadyAbsent": true});
            let told = unasked.map(|unasked| {
                format!("nothing records service {} here, and the Docker Engine at {place} has nothing of it; {unasked}", service.name)
            });
            apply::warn(&mut answer, told.into_iter().collect());
            Ok(answer)
        }
        Ok((place, commands)) => Err(Failure::new(
            "conflict",
            format!(
                "nothing records service {} any more, and the Docker Engine at {place} still has what was made for it, which stays; to remove it with its data: {}",
                service.name,
                commands.join("; ")
            ),
        )),
        Err(failure) => {
            let told = format!(
                "nothing of service {} is recorded here, and whether the Docker Engine still has its data volume {volume} was not checked: {}; docker volume ls --filter name={volume} shows it",
                service.name, failure.message
            );
            let mut answer = json!({"deleted": true, "purged": false, "alreadyAbsent": true, "warnings": [told]});
            apply::warn(&mut answer, unasked.into_iter().collect());
            Ok(answer)
        }
    }
}
/// `vm delete --forget` (requirement 13.28): the address and the records go,
/// and no engine is asked. What may be left there is told by name, since
/// nothing here knows it afterwards; a volume of the same names is found again
/// by the next registration.
pub async fn forget(context: &Context, openers: &Openers, cancel: &CancellationToken) -> Result<Value> {
    let service = context.service();
    let _registration = context.store.lock(LockName::Registration, Duration::from_secs(60), cancel).await?;
    is_unused(service)?;
    if !is_known(service) {
        return Err(switch::missing(&context.name));
    }
    let left = maybe_left(context);
    let docker = service.recorded().ok().flatten().map_or_else(|| "docker".into(), |holdings| holdings.place.docker());
    let _lifecycle = switch::close(context, openers, cancel).await?;
    service.remove_all()?;
    let (place, names) = (&left["engine"], &left["filter"]);
    let place = place.as_str().map_or_else(|| "the Docker Engine, whose address is not known".into(), |place| format!("the Docker Engine at {place}"));
    let told = format!(
        "no engine was asked: in {place} the container of service {0} may still run, and its network and data volume may be there; {docker} ps --all --filter {1}, {docker} network ls --filter {1} and {docker} volume ls --filter {1} show them",
        context.name,
        names.as_str().unwrap_or_default()
    );
    Ok(json!({"deleted": true, "forgotten": true, "mayBeLeft": left, "warnings": [told]}))
}
/// From what can be read of the records; the filter finds the rest.
fn maybe_left(context: &Context) -> Value {
    let (service, home) = (context.service(), context.store.home.to_string());
    let holdings = service.recorded();
    // Everything has the hash of the home that made it.
    let there = holdings.as_ref().ok().and_then(Option::as_ref);
    let made_by = there.map_or(home.as_str(), |holdings| &holdings.home);
    let name = |object: &Object| service.names().name(object).replacen(&home, made_by, 1);
    let previous = service.read::<Replacement>(Record::Replacement).ok().flatten();
    let numbers = there.into_iter().flat_map(|holdings| holdings.containers.keys()).filter_map(|number| Number::new(number));
    let numbers = numbers.chain(service.spec().ok().flatten().map(|spec| spec.number));
    let numbers = numbers.chain(previous.and_then(|record| Some(wake::previous(service, &record).ok()?.number)));
    let containers: BTreeSet<_> = numbers.map(|number| name(&Object::Service(number))).collect();
    let volume = there.is_none_or(|holdings| holdings.volume.is_some()).then(|| name(&Object::Volume));
    json!({
        "engine": there.map(|holdings| holdings.place.to_string()),
        "containers": containers,
        "network": name(&Object::Network),
        "volume": volume,
        "filter": format!("name=hamn.{made_by}.{}.", context.name),
    })
}
/// Two services that cannot be read must not keep each other from being
/// deleted, so one that cannot itself is nobody's target.
fn is_unused(service: Service<'_>) -> Result<()> {
    let users = match service.store.set()?.users(service.name) {
        Ok(users) => users,
        Err(_) if !matches!(service.definition(), Ok(Some(_))) => return Ok(()),
        Err(error) => {
            let why = wake::not_valid(error).message;
            return Err(Failure::new(
                "operationFailed",
                format!("cannot tell whether another service connects to {}: {why}", service.name),
            ));
        }
    };
    if users.is_empty() {
        return Ok(());
    }
    let users = users.join(", ");
    Err(Failure::new(
        "conflict",
        format!(
            "service {} cannot be deleted: these services connect to it: {users}; delete them, or take it out of their connects, first",
            service.name
        ),
    ))
}
/// Whether its folder is one of ours, before all of it is removed.
fn is_known(service: Service<'_>) -> bool {
    let is_there = |found: Result<bool>| found.unwrap_or(false);
    !matches!(service.recorded(), Ok(None)) || is_there(service.is_registered()) || is_there(service.is_deleted())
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
            fake_engine::FakeEngine,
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
        assert_eq!(told(&home.store, &openers, &request("vm env")).await.unwrap_err().code, "unsupportedOperation");
        let sized = Request { memory: Some(4), ..request("vm start") };
        assert!(told(&home.store, &openers, &sized).await.unwrap_err().message.contains("vm apply"));
        service.set_deleted(true).unwrap();
        assert_eq!(told(&home.store, &openers, &request("vm stop")).await.unwrap_err().code, "notFound");
        for words in ["vm start", "vm reset"] {
            let failure = told(&home.store, &openers, &request(words)).await.unwrap_err();
            assert!(failure.code == "notFound" && failure.message.contains("vm apply"), "{words}: {}", failure.message);
        }
        // An engine is asked whether something of it is left there.
        let purge = Request { purge: true, profile: Some("never".into()), ..request("vm delete") };
        let engine = FakeEngine::start().await;
        let answer = answer(home.store.clone(), &engine.engines(), &openers, &purge, &CancellationToken::new(), None).await;
        assert_eq!(answer.unwrap(), json!({"deleted": true, "purged": true, "alreadyAbsent": true}));
        assert!(engine.requests().iter().all(|request| request.starts_with("GET ")), "{:?}", engine.requests());
        assert!(!home.store.root.join("never").exists());
    }

    /// Requirement 12.11.
    #[tokio::test]
    async fn a_file_that_is_no_definition_is_a_failure_with_its_stage() {
        let home = TestHome::new("nofile");
        let file = home.path.join("web.yaml");
        let apply = Request { file: Some(file.to_str().unwrap().into()), ..request("vm apply") };
        for text in [None, Some("kind: Service\n"), Some("\t")] {
            if let Some(text) = text {
                std::fs::write(&file, text).unwrap();
            }
            let failure = told(&home.store, &Openers::default(), &apply).await.unwrap_err();
            assert_eq!(failure.code, "invalidRequest", "{}", failure.message);
            assert_eq!(failure.details, Some(switch::details("definition")), "{text:?}");
        }
    }

    /// Requirement 12.20: what the end of the time leaves is told as after a cancel.
    #[tokio::test]
    async fn an_apply_out_of_time_tells_its_stage() {
        let (bench, home) = (Bench::new("c-late").await, TestHome::new("c-late-file"));
        let file = home.path.join("web.yaml");
        let text = "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: web}\nspec: {image: {profile: default, reference: app}, \
                    port: 80, cpus: 1, memoryMiB: 128, rootGiB: 1}\n";
        std::fs::write(&file, text).unwrap();
        let _held = bench.store.try_lock(LockName::Registration).unwrap().unwrap();
        let late = Request { timeout: 1, file: Some(file.to_str().unwrap().into()), ..request("vm apply") };
        let engines = &bench.context("web").engines;
        let answer = answer(bench.store.clone(), engines, &bench.openers, &late, &CancellationToken::new(), None).await;
        let failure = answer.unwrap_err();
        let told = "not finished within 1 s; cancelled while another command adds, changes or removes a service";
        assert_eq!((failure.code.as_str(), failure.message.as_str()), ("timeout", told));
        assert_eq!(failure.details, Some(switch::details("definition")));
    }

    #[tokio::test]
    async fn a_stop_that_has_nothing_to_stop_succeeds_and_is_recorded() {
        let bench = Bench::new("c-stop").await;
        bench.add("web", &bench.app, "").await;
        let (engines, cancel) = (&bench.context("web").engines, CancellationToken::new());
        for _ in 0..2 {
            let row = answer(bench.store.clone(), engines, &Openers::default(), &request("vm stop"), &cancel, None).await;
            let row = row.unwrap();
            assert_eq!((&row["state"], &row["lastOperation"]["status"]), (&json!("stopped"), &json!("completed")));
        }
        assert!(bench.store.service("web").unwrap().operation().stopped_ms.is_some());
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
        home.add("web", TestHome::CONFIG);
        let _held = home.store.try_lock(LockName::Lifecycle("web".into())).unwrap().unwrap();
        let short = Request { timeout: 1, ..request("vm stop") };
        let failure = told(&home.store, &Openers::default(), &short).await.unwrap_err();
        let told = "not finished within 1 s; cancelled while another command or a run holds service web; ";
        assert!(failure.code == "timeout" && failure.message.starts_with(told), "{}", failure.message);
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
        // The rule that macOS has: `context` is relative to the name that was given.
        for (path, profile, holds) in [(&file, None, &folder), (&link, None, &home.path), (&link, Some("web"), &home.path)] {
            let (request, name) = read(path, profile).unwrap();
            assert_eq!((name.as_str(), request.folder.as_path()), ("web", holds.as_path()));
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
#[cfg(all(test, unix))]
#[path = "life_tests.rs"]
mod life;
