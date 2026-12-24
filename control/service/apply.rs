//! `vm apply` up to the point where a service that is there has to give way: the
//! order of a registration, what is taken back when it fails, and `--dry-run`
//! (design 17.8). The rest of `--start` is `replace`.
use super::{
    address::Openers,
    admission,
    engine::{Engine, Reach},
    objects::{self, GRACE, Probes},
    policy::{
        Definition, Field,
        engine::{Address, local_address},
        identity::{Number, Object},
        system::System,
    },
    spec::{self, Spec},
    store::{Holdings, LockName, Place, Service, Store},
    switch::{self, Purpose, Started},
    wake::{self, Context},
};
use crate::{
    model::{Failure, Result},
    platform::{self, Platform},
    stream::Events,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

pub struct Request {
    pub definition: Vec<u8>,
    /// Of the file, links resolved: what `context` is relative to.
    pub folder: std::path::PathBuf,
    pub dry_run: bool,
    pub start: bool,
    /// When the request's time is over.
    pub until: tokio::time::Instant,
}
/// The whole command. Until the service is stopped or config.yaml is written,
/// everything that was made is removed again after a failure or a cancel, but
/// not a new data volume, which the failure names.
///
/// Not yet: `--dry-run`, `image.build`, an image that the engine has to pull,
/// `data`, a change of a service that is registered, and its move to another
/// engine. Each is refused before anything is made.
pub async fn apply(
    context: &Context,
    openers: &Openers,
    request: Request,
    cancel: &CancellationToken,
    _events: Option<&Events>,
) -> Result<Value> {
    let (store, service) = (&context.store, context.service());
    let definition = Definition::parse(wake::host(store), &request.definition).map_err(wake::not_valid)?;
    if definition.name() != context.name {
        return Err(Failure::new(
            "invalidRequest",
            format!("the file defines service {}, not {}", definition.name(), context.name),
        ));
    }
    let source = spec::source(&definition);
    let has_data = definition.string(field("data.mountPoint")).is_some();
    let reference = match source.reference {
        Some(reference) if !request.dry_run && !has_data => reference,
        _ => {
            return Err(Failure::new(
                "unsupportedOperation",
                "on this system only a service with image.reference and without data can be registered yet, and without --dry-run",
            ));
        }
    };
    fits_beside(store, &definition)?;
    let settings = request.start.then(admission::settings).transpose()?;

    let place = chosen(store.system)?;
    let engine = context.engines.engine(&place)?;
    let described = engine.describe().await.map_err(|fault| fault.failure("ask the engine what it is"))?;
    same_engine(context, &place, &described.id).await?;
    let found = engine.image(&reference).await.map_err(|fault| fault.failure("find the image"))?;
    let image = found.ok_or_else(|| {
        Failure::new("notFound", format!("the Docker Engine has no image {reference}; get it with docker pull"))
    })?;
    let platform = format!("linux/{}", image.architecture);
    if platform != described.info.architecture.platform() {
        return Err(Failure::new(
            "operationFailed",
            format!("image {reference} is for {platform} and the engine for {}", described.info.architecture.platform()),
        ));
    }

    let _registration = store.lock(LockName::Registration, Duration::from_secs(60), cancel).await?;
    fits_beside(store, &definition)?;
    if service.settle()?.is_some() {
        return Err(Failure::new("conflict", "a replacement was interrupted; use vm start or vm delete first"));
    }
    let next = stored(service, definition, &image.id)?;
    if !next.is_new && service.holdings()?.is_some_and(|holdings| holdings.engine_id != described.id) {
        return Err(Failure::new(
            "unsupportedOperation",
            format!(
                "service {} is registered on another engine, and moving one is not supported on this system yet; use vm delete first",
                context.name
            ),
        ));
    }
    let action = if next.is_new {
        let first = Holdings {
            schema_version: 1,
            home: store.home.to_string(),
            place,
            engine_id: described.id,
            opener: None,
            volume: None,
            network_id: None,
            containers: Default::default(),
            root_disk_lost_ms: None,
            shared_kernel: None,
            isolation: None,
            not_applied: Vec::new(),
        };
        register(context, &engine, first, &next, cancel).await?;
        "create"
    } else {
        "none"
    };
    service.update_holdings(|holdings| holdings.root_disk_lost_ms = None)?;
    let started = match &settings {
        None => None,
        Some(settings) => Some(switch::bring_up(context, openers, Purpose::Start, settings, cancel).await),
    };
    // Also the container that a killed `vm apply` had asked for, which the engine
    // can make after the sweep of `register`. Under the lock that is held here;
    // `commands::start` would wait for it.
    let left = async {
        if service.settle()?.is_none() {
            objects::sweep(&engine, service).await?;
        }
        Result::Ok(())
    };
    if let Err(failure) = left.await {
        crate::query_process::report(failure.message);
    }
    let started = started.transpose()?;
    Ok(answer(&context.name, action, service.version()?, started.as_ref()))
}
fn answer(name: &str, action: &str, version: Option<String>, started: Option<&Started>) -> Value {
    let mut answer = json!({
        "profile": name,
        "kind": "Service",
        "action": action,
        "changes": [],
        "dryRun": false,
        "version": version,
    });
    if let Some(started) = started {
        answer["started"] = started.launched.into();
        answer["address"] = json!(started.address);
        answer["startedTargets"] = started
            .targets
            .iter()
            .map(|(name, result, message)| json!({"name": name, "result": result, "message": message}))
            .collect();
        answer["warnings"] = json!(started.warnings);
    }
    answer
}
/// The definition as it will be stored: image ID, number, secrets of this
/// environment or of the stored one.
struct Next {
    /// config.yaml.
    text: String,
    spec: Spec,
    /// Otherwise it is the one that is stored already.
    is_new: bool,
}
/// Registration lock held. `unsupportedOperation` for a service that is there
/// and differs.
fn stored(service: Service<'_>, mut definition: Definition, image_id: &str) -> Result<Next> {
    let present = service.definition()?;
    let names: Vec<_> = definition.entries(field("secretEnv")).map(|(_, name)| name.to_owned()).collect();
    for name in names {
        let given = std::env::var(&name).ok();
        let kept = present.as_ref().and_then(|present| Some(present.secret(&name)?.expose().to_owned()));
        let value = given.or(kept).ok_or_else(|| {
            Failure::new("configurationInvalid", format!("secretEnv names {name}, which is not set in this environment"))
        })?;
        definition.set_secret(&name, &value).map_err(wake::not_valid)?;
    }
    let number = match present.as_ref().and_then(|present| present.string(field("stored.rootDisk"))) {
        Some(number) => number.to_owned(),
        None => Number::random(wake::random()?).root_disk(),
    };
    definition.set(field("stored.rootDisk"), &number).map_err(wake::not_valid)?;
    definition.set(field("stored.imageId"), image_id).map_err(wake::not_valid)?;
    if present.as_ref().is_some_and(|present| present.diff(&definition) != 0) {
        return Err(Failure::new(
            "unsupportedOperation",
            format!("service {} is there, and changing one is not supported on this system yet", service.name),
        ));
    }
    let text = definition.text().map_err(wake::not_valid)?;
    Ok(Next {
        text: String::from_utf8_lossy(text.as_bytes()).into_owned(),
        spec: spec::spec(&definition)?,
        is_new: present.is_none(),
    })
}
fn field(key: &str) -> Field {
    Field::named(key).expect("a key of the definition")
}
/// The checks among services (requirement 1.3, design 5.6): without the lock
/// first, then again under it.
fn fits_beside(store: &Store, next: &Definition) -> Result<()> {
    store.set()?.check(next).map_err(wake::not_valid)
}
/// The engine that Docker's own command uses here.
fn chosen(system: System) -> Result<Place> {
    let platform = match system {
        System::Linux => Platform::LinuxHost,
        System::Windows => Platform::Wsl,
    };
    let endpoint = platform::host_endpoint(platform, std::env::var_os("DOCKER_HOST").as_deref())?;
    match local_address(system, &endpoint).map_err(|reason| Failure::new("operationFailed", reason))? {
        Address::Unix(path) => Ok(Place::Unix(path)),
        Address::Pipe(name) => Ok(Place::Pipe(name)),
    }
}
/// A new service, from its tag to its config.yaml. The lifecycle lock is held
/// throughout: nothing can wake it before.
async fn register(
    context: &Context,
    engine: &Engine,
    first: Holdings,
    next: &Next,
    cancel: &CancellationToken,
) -> Result<()> {
    let service = context.service();
    let _lifecycle =
        context.store.lock(LockName::Lifecycle(context.name.clone()), Duration::from_secs(120), cancel).await?;
    // What an interrupted registration or delete left.
    if service.holdings()?.is_some_and(|holdings| holdings.engine_id == first.engine_id) {
        objects::sweep(engine, service).await?;
        service.update_holdings(|holdings| holdings.place = first.place)?;
    } else {
        service.set_first_holdings(&first)?;
    }
    let tag = service
        .names()
        .image_tag(&next.spec.image_id)
        .ok_or_else(|| Failure::new("invalidResponse", "the Docker Engine gave the image an ID that is no digest"))?;
    let made = async {
        engine.tag(&next.spec.image_id, &tag).await.map_err(|fault| fault.failure("tag the image"))?;
        let site = wake::site(context).await?;
        objects::create(&site, service, &next.spec).await?;
        if cancel.is_cancelled() {
            return Err(Failure::new("cancelled", "nothing was registered"));
        }
        service.set_config(&next.text)
    }
    .await;
    if let Err(failure) = made {
        let undone = async {
            // Also a probe that the engine made and did not confirm.
            let (known, within) = ([next.spec.number.clone()], Duration::from_secs(40));
            objects::quiet(engine, service, &known, Probes::Remove, GRACE, within)
                .await
                .map_err(|fault| fault.failure("stop what was made"))?;
            objects::remove_all(engine, service, false).await?;
            objects::untag(engine, &tag).await
        };
        return Err(match undone.await {
            Ok(()) => failure,
            Err(left) => {
                Failure { message: format!("{}; what was made is still there: {}", failure.message, left.message), ..failure }
            }
        });
    }
    service.set_deleted(false)
}
/// Requirement 13.17: a service that is recorded on another engine is refused,
/// with both addresses, unless that engine is reached and has neither a
/// container nor the volume of it. `Ok(())` also for one that is new or deleted.
async fn same_engine(context: &Context, wanted: &Place, engine_id: &str) -> Result<()> {
    let service = context.service();
    let Some(holdings) = service.holdings()?.filter(|holdings| holdings.engine_id != engine_id) else {
        return Ok(());
    };
    let refused = |why: String| {
        Failure::new(
            "conflict",
            format!(
                "service {} is registered on {} and not on {}: {why}; to change the engine, use vm delete first",
                context.name,
                Reach::Place(holdings.place.clone()),
                Reach::Place(wanted.clone())
            ),
        )
    };
    let asking = "ask the other engine";
    let (engine, _) = wake::reach(context).await.map_err(|failure| refused(failure.message))?;
    let listed = engine.containers(&service.store.home.label()).await.map_err(|fault| fault.failure(asking))?;
    let has = |id: &str| holdings.containers.values().any(|made| made.id == id);
    let owned = listed.iter().any(|container| {
        let owned = service.store.home.owned(&container.name, &container.labels, has(&container.id));
        owned.is_some_and(|(name, _)| name == service.name)
    });
    let volume = service.names().name(&Object::Volume);
    if owned || engine.volume(&volume).await.map_err(|fault| fault.failure(asking))?.is_some() {
        return Err(refused("its container or its data is there".into()));
    }
    Ok(())
}

#[cfg(test)]
#[path = "apply_tests.rs"]
mod tests;
