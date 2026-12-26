//! `vm apply`: what is refused before anything is made, the order of a
//! registration, and what is taken back when it fails (design 17.8). `plan` is
//! the answer of `--dry-run`; how a service that is there gives way to its new
//! version is `replace`.
//!
//! A data volume is made, adopted or left here, and never removed or replaced,
//! whatever fails: only `vm delete --purge` does that.
use super::{
    address::Openers,
    admission::{self, Settings},
    engine::{Container, Described, Engine, Fault, Image, Reach},
    image::{Chosen, Ours},
    folders, image,
    objects::{self, GRACE, Probes, Volume},
    plan,
    policy::{
        self, Definition, FIELDS, Field,
        change::{Change, classify},
        engine::{Address, local_address},
        identity::{Number, Object},
        resources::NoMemoryLimit,
        system::System,
    },
    probe::{self, Site},
    replace::{self, Before, Went},
    spec::{self, Spec},
    store::{Holdings, LockName, On, Place, Record, Service, Store},
    switch::{self, Purpose},
    view,
    wake::{self, Context},
    wsl,
};
use crate::{
    build_text::patterns,
    docker_build,
    model::{Failure, Result},
    platform::{self, Platform},
    stream::Events,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// For a probe that was given up, until the engine has made and removed it.
const PROBES: Duration = Duration::from_secs(20);

pub struct Request {
    pub definition: Vec<u8>,
    /// The one that holds the name of the file: what `context` is relative to.
    pub folder: std::path::PathBuf,
    pub dry_run: bool,
    pub start: bool,
    /// When the request's time is over.
    pub until: Instant,
}
/// The whole command. Until the service is stopped or config.yaml is written,
/// everything that was made is removed again after a failure or a cancel, but
/// not a data volume, which the failure names. Every failure has `details` with
/// its `stage`, and what the service or a build printed without a secret.
pub async fn apply(
    context: &Context,
    openers: &Openers,
    request: Request,
    cancel: &CancellationToken,
    events: Option<&Events>,
) -> Result<Value> {
    let service = context.service();
    let mut hidden = switch::secrets_of(service);
    hidden.extend(given(&context.store, &request.definition));
    let mut remarks = Vec::new();
    let answer = applied(context, openers, request, cancel, events, &mut remarks).await;
    // This process may end now, and nobody else knows of them.
    let _ = tokio::time::timeout(PROBES, wake::made(context)).await;
    hidden.extend(switch::secrets_of(service));
    let answer = match answer {
        Ok(mut answer) => {
            warn(&mut answer, remarks);
            Ok(answer)
        }
        Err(failure) => {
            let mut failure = at("definition", failure);
            switch::warn(&mut failure, remarks);
            Err(failure)
        }
    };
    switch::cleaned(answer, &hidden)
}
/// To the `warnings` of an answer, which has none when there is nothing to tell.
pub fn warn(answer: &mut Value, more: Vec<String>) {
    if more.is_empty() {
        return;
    }
    let more = more.into_iter().map(Value::from);
    match answer["warnings"].as_array_mut() {
        Some(warnings) => warnings.extend(more),
        None => answer["warnings"] = more.collect(),
    }
}
/// The values that this environment has for the secrets of a definition file.
fn given(store: &Store, text: &[u8]) -> Vec<Vec<u8>> {
    let Ok(definition) = Definition::parse(wake::host(store), text) else { return Vec::new() };
    let mut values = spec::secrets(&definition);
    let names = definition.entries(field("secretEnv")).map(|(_, name)| name);
    values.extend(names.filter_map(std::env::var_os).map(std::ffi::OsString::into_encoded_bytes));
    patterns(values)
}
async fn applied(
    context: &Context,
    openers: &Openers,
    request: Request,
    cancel: &CancellationToken,
    events: Option<&Events>,
    remarks: &mut Vec<String>,
) -> Result<Value> {
    let (store, service) = (&context.store, context.service());
    let mut next = Definition::parse(wake::host(store), &request.definition).map_err(invalid)?;
    if next.name() != context.name {
        return Err(Failure::new(
            "invalidRequest",
            format!("the file defines service {}, not {}", next.name(), context.name),
        ));
    }
    let home = platform::config_home(cfg!(windows), |name| std::env::var_os(name));
    folders::resolve(&mut next, &request.folder, home.as_deref().map(Path::new), store.system)?;
    fits_sockets(service)?;
    let source = spec::source(&next);
    if let Some(build) = &source.build {
        docker_build::secrets(build.secrets.iter().map(String::as_str)).map_err(|failure| at("build", failure))?;
    }
    let present = Present::read(service)?;
    complete(present.definition.as_ref(), &mut next)?;
    storable(&mut next)?;
    fits_beside(store, &next)?;
    if next.number(field("atLogin")) == Some(1) {
        let recorded = service.recorded()?.and_then(|holdings| holdings.opener);
        openers.choose(store, recorded).await?.can_open(service, true)?;
    }
    let settings = request.start.then(admission::settings).transpose()?;

    // Of one that runs `admission::look` counts what it gives back.
    if settings.is_some() && !request.dry_run && matches!(service.read::<On>(Record::On), Ok(None)) {
        let judged = admission::first_look(&context.engines.windows, service, &spec::spec(&next)?, Some(0))?;
        judged.map_err(|refusal| {
            let message =
                format!("service {} was not started, and nothing was changed: {}", context.name, admission::sentence(&refusal));
            at("stop", Failure { details: Some(refusal), ..Failure::new("admissionRefused", message) })
        })?;
    }
    let profile = next.string(field("image.profile")).unwrap_or("default").to_owned();
    let place = tokio::select! {
        place = engine_of(context, &profile, !request.dry_run, remarks) => place?,
        () = cancel.cancelled() => return Err(Failure::new("cancelled", "cancelled, and the service was not changed")),
    };
    let engine = context.engines.engine(&place)?;
    let described = engine.describe().await.map_err(|fault| fault.failure("ask the engine what it is"))?;
    if let Place::Wsl { distribution, .. } = &place
        && described.info.is_docker_desktop
    {
        return Err(wsl::not_its_own(distribution));
    }
    if !described.info.abilities.memory {
        return Err(Failure::new("operationFailed", NoMemoryLimit));
    }
    let moves = !same_engine(context, (&place, &engine), &described.id, remarks).await?;
    let size_gib = next.number(field("data.sizeGiB"));
    if !moves {
        fits_volume(service, &present, size_gib)?;
    }
    if request.dry_run {
        let about = plan::About {
            place: &place,
            engine: &engine,
            described: &described,
            file_version: Sha256::digest(&request.definition).iter().map(|byte| format!("{byte:02x}")).collect(),
            moves,
            until: request.until,
        };
        return plan::plan(context, openers, about, present, next, &source, cancel).await;
    }
    if let Some(settings) = settings.as_ref().filter(|_| present.definition.is_none()) {
        let spec = spec::spec(&next)?;
        let judged = admission::look_before(&context.engines, service, (&engine, &described), &spec, &settings.limits);
        judged.await?.transpose().map_err(|refusal| not_registered(&context.name, refusal))?;
    }
    // A build can take minutes, and the same is asked again after it.
    let changes = |present| Ok(moves || compare(present, &next)?.0 != Change::Same);
    if (settings.is_none() || moves) && present.definition.as_ref().map_or(Ok(false), changes)? {
        stopped(context, openers).await?;
    }
    let recorded = built_images(store, &context.name, &described.id)?;
<<<<<<< HEAD
    let chosen = image::choose(&engine, &context.engines.windows, &source, &recorded, cancel, events).await?;
    let work = Work { context, openers, engine: &engine, settings, until: request.until, cancel };
=======
    let chosen = image::choose(&engine, &source, &recorded, cancel, events).await?;
    let work = Work { context, openers, engine: &engine, settings, until: request.until, cancel, hidden: switch::secrets_of(service) };
>>>>>>> origin/fix/5
    let first = first_holdings(store, place, described.id.clone());
    let mut told = Told::default();
    let changed = match usable(&chosen.image, &described, &next) {
        Ok(()) => work.change(present, next, &chosen, first, moves, &mut told).await,
        Err(failure) => Err(at("convert", failure)),
    };
    let Told { mut warnings, mut left, .. } = told;
    left.extend(chosen.stays.clone());
    if let Some(temporary) = &chosen.temporary {
        left.extend(image::forget(&engine, temporary, |_| chosen.is_ours).await);
    }
    match changed {
        Ok(mut answer) => {
            warnings.extend(left);
            if !warnings.is_empty() {
                answer["warnings"] = json!(warnings);
            }
            Ok(answer)
        }
        Err(mut failure) => {
            switch::warn(&mut failure, left);
            Err(failure)
        }
    }
}
/// A first `vm apply --start` that does not fit, before anything of it is there.
/// macOS judges at the stage where it would stop an earlier version.
fn not_registered(name: &str, refusal: Value) -> Failure {
    let message = format!("service {name} was not registered or started: {}", admission::sentence(&refusal));
    at("stop", Failure { details: Some(refusal), ..Failure::new("admissionRefused", message) })
}
/// `details` of macOS: the first stage that is told stays.
pub fn at(stage: &str, mut failure: Failure) -> Failure {
    let mut details = switch::details(stage);
    let told = failure.details.take().unwrap_or_default();
    for (member, value) in told.as_object().into_iter().flatten() {
        details[member] = value.clone();
    }
    failure.details = Some(details);
    failure
}

/// The file or the environment has to change, and not what is stored.
fn invalid(error: policy::Error) -> Failure {
    with_code("invalidRequest", error)
}
/// What is stored rules it out.
pub fn conflict(error: policy::Error) -> Failure {
    with_code("conflict", error)
}
fn with_code(code: &str, error: policy::Error) -> Failure {
    let is_told = !matches!(error, policy::Error::NoMemory);
    let failure = wake::not_valid(error);
    if is_told { Failure { code: code.into(), ..failure } } else { failure }
}

/// What is stored before the change.
pub struct Present {
    /// `None`: not registered, or deleted.
    pub definition: Option<Definition>,
    pub version: Option<String>,
    is_deleted: bool,
    /// The engine of the record.
    engine: Option<(Place, String)>,
}
impl Present {
    fn read(service: Service<'_>) -> Result<Self> {
        let is_deleted = service.is_deleted()?;
        let engine = service.holdings()?.map(|holdings| (holdings.place, holdings.engine_id));
        // Of the same bytes: another command can write it between two reads, and a
        // version that this definition does not have would hide that.
        let (definition, version) = match service.stored()? {
            Some((definition, version)) => (Some(definition), Some(version)),
            None => (None, service.version()?),
        };
        Ok(Self { definition, version, is_deleted, engine })
    }
    /// Whether `other` was read before anything of this changed.
    fn is_same(&self, other: &Self) -> bool {
        (&self.version, self.is_deleted, &self.engine) == (&other.version, other.is_deleted, &other.engine)
    }
}
pub fn field(key: &str) -> Field {
    Field::named(key).expect("a key of the definition")
}
/// The secrets of this environment or else those that are stored, and the
/// container of now (requirement 12.14). What needs another one is `compare`'s.
fn complete(present: Option<&Definition>, next: &mut Definition) -> Result<()> {
    let names: Vec<_> = next.entries(field("secretEnv")).map(|(_, name)| name.to_owned()).collect();
    for name in names {
        let given = match std::env::var(&name) {
            Ok(given) => Some(given),
            Err(std::env::VarError::NotPresent) => None,
            Err(std::env::VarError::NotUnicode(_)) => {
                return Err(Failure::new("invalidRequest", format!("the value of {name} is not UTF-8")));
            }
        };
        let kept = || Some(present?.secret(&name)?.expose().to_owned());
        let value = given.or_else(kept).ok_or_else(|| {
            Failure::new("invalidRequest", format!("secretEnv names {name}, which is not set in this environment"))
        })?;
        next.set_secret(&name, &value).map_err(invalid)?;
    }
    if let Some(number) = present.and_then(|present| present.string(field("stored.rootDisk"))) {
        next.set(field("stored.rootDisk"), number).map_err(wake::not_valid)?;
    }
    Ok(())
}
const NO_IMAGE: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000000";
/// Whether config.yaml can hold it, with stand-ins for what is not known yet:
/// better now than after a build.
fn storable(next: &mut Definition) -> Result<()> {
    next.set(field("stored.imageId"), NO_IMAGE).map_err(wake::not_valid)?;
    if next.string(field("stored.rootDisk")).is_none() {
        let number = Number::random(wake::random()?).root_disk();
        next.set(field("stored.rootDisk"), &number).map_err(wake::not_valid)?;
    }
    next.text().map_err(invalid).map(|_| ())
}
/// As in the answer: without a value of `env` or of a secret. Without an image
/// yet, everything but that.
pub fn changes(present: &Definition, next: &Definition) -> Result<Value> {
    let changes = present.changes(next).map_err(wake::not_valid)?;
    let mut changes: Vec<Value> = serde_json::from_slice(changes.as_bytes())
        .map_err(|error| Failure::new("operationFailed", format!("the changes are no JSON: {error}")))?;
    changes.retain(|change| change["key"] != "image.id" || change["to"] != NO_IMAGE);
    Ok(changes.into())
}
/// What the change asks for, and the keys that need a new container. Without
/// an image yet, everything but that.
pub fn compare(present: &Definition, next: &Definition) -> Result<(Change, Vec<&'static str>)> {
    let mut differing = present.diff(next);
    if next.string(field("stored.imageId")) == Some(NO_IMAGE) {
        differing &= !field("stored.imageId").bit();
    }
    let data_in_both = [present, next].iter().all(|one| one.string(field("data.mountPoint")).is_some());
    let index = |key: &str| Field::named(key).map(|field| field.bit().trailing_zeros());
    let class = |bits| {
        classify(bits, index, data_in_both)
            .map_err(|unknown| Failure::new("operationFailed", format!("a changed setting is not known: {unknown:?}")))
    };
    let change = class(differing)?;
    if change == Change::Refused {
        return Err(Failure::new(
            "conflict",
            "data.sizeGiB cannot change; vm delete --purge removes the service with its data volume",
        ));
    }
    let named = [
        ("the image", "stored.imageId"), ("rootGiB", "rootGiB"), ("env", "env"), ("secretEnv", "secretEnv"),
        ("secretEnv", "stored.secrets"), ("command", "command"), ("args", "args"), ("connects", "connects"),
        ("data", "data.mountPoint"), ("data", "data.sizeGiB"),
    ];
    let mut keys = Vec::new();
    for bit in (0..FIELDS).map(|index| 1 << index).filter(|bit| differing & bit != 0) {
        if class(bit)? == Change::NewContainer {
            let name = named.iter().find(|(_, key)| field(key).bit() == bit).map_or("a setting", |(name, _)| name);
            if !keys.contains(&name) {
                keys.push(name);
            }
        }
    }
    Ok((change, keys))
}

/// The checks among services (requirement 1.3, design 5.6): without the lock
/// first, then again under it.
fn fits_beside(store: &Store, next: &Definition) -> Result<()> {
    store.set()?.check(next).map_err(conflict)
}
/// Requirement 11.16. Nothing listens at a path on Windows.
fn fits_sockets(service: Service<'_>) -> Result<()> {
    let dir = service.dir();
    if cfg!(windows) || dir.join("mesh.sock").as_os_str().len() <= 107 {
        return Ok(());
    }
    let why = "is too long for the Unix sockets of a service; use a shorter name";
    Err(Failure::new("invalidRequest", format!("{} {why}", dir.display())))
}
/// Requirement 1.7, by the record of the volume: a definition without `data`
/// may have come between. A registration that never came to its end has not
/// settled the size.
fn fits_volume(service: Service<'_>, present: &Present, size_gib: Option<u32>) -> Result<()> {
    let volume = service.holdings()?.and_then(|holdings| holdings.volume);
    let settled = volume.filter(|_| present.definition.is_some() || present.is_deleted);
    match (settled, size_gib) {
        (Some(volume), Some(size)) if volume.size_gib != size => Err(Failure::new(
            "conflict",
            format!(
                "data.sizeGiB cannot change from {} to {size}: the data volume {} is there; vm delete --purge removes it with its contents",
                volume.size_gib,
                service.names().name(&Object::Volume)
            ),
        )),
        _ => Ok(()),
    }
}
/// The engine that this `image.profile` means, which listens then: on Windows it can
/// be that of a distribution (requirement 15.2). `may_start`: one that is off is
/// started, and `remarks` says so.
async fn engine_of(
    context: &Context,
    profile: &str,
    may_start: bool,
    remarks: &mut Vec<String>,
) -> Result<Place> {
    if context.store.system == System::Linux {
        let place = chosen(System::Linux)?;
        // Requirement 12.4.
        if context.engines.would_start(&place).await? {
            return Err(Failure::new(
                "dockerUnreachable",
                format!("the Docker Engine at {place} is off, and vm apply does not start it; start it first, for example with docker version"),
            ));
        }
        return Ok(place);
    }
    let picked = context.engines.windows.pick(profile, may_start, remarks).await?;
    wake::listens(&context.engines, &picked.place, picked.was_off).await?;
    Ok(picked.place)
}
/// The engine that Docker's own command uses here.
pub fn chosen(system: System) -> Result<Place> {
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
/// Whether an image can run as this definition says (requirement 12.15).
pub fn usable(image: &Image, described: &Described, next: &Definition) -> Result<()> {
    let (own, engine) = (format!("linux/{}", image.architecture), described.info.architecture.platform());
    if own != engine {
        return Err(Failure::new("operationFailed", format!("the image is for {own}, and the engine runs {engine}")));
    }
    let is_told = ["command", "args"].iter().any(|key| next.entries(field(key)).next().is_some());
    if !image.has_command && !is_told {
        let why = "the image has neither ENTRYPOINT nor CMD, and the definition has no command";
        return Err(Failure::new("operationFailed", why));
    }
    Ok(())
}
/// The address is closed, else `conflict`.
async fn stopped(context: &Context, openers: &Openers) -> Result<()> {
    if replace::state(context, openers).await? == Before::Stopped { Ok(()) } else { Err(not_stopped(&context.name)) }
}
fn not_stopped(name: &str) -> Failure {
    Failure::new(
        "conflict",
        format!("service {name} is not stopped, and nothing was changed: use vm stop --profile {name} first, or vm apply --start"),
    )
}
/// Whether what the service has is in this engine or nowhere. `Ok(false)`: it
/// moves, and the other engine has at most the volume of a `vm delete`.
/// Requirement 13.17: a service that is not deleted is refused, with both
/// addresses, unless the recorded engine is reached and has neither a container
/// nor the volume of it.
async fn same_engine(
    context: &Context,
    (wanted, engine): (&Place, &Engine),
    engine_id: &str,
    remarks: &mut Vec<String>,
) -> Result<bool> {
    let service = context.service();
    let Some(holdings) = service.holdings()? else { return Ok(true) };
    let is_gone = context.engines.windows.is_gone(&holdings.place);
    if holdings.engine_id == engine_id {
        // An imported copy of a distribution has the ID of the first, and data of
        // its own. The first can be gone since: then this is it under another name.
        let is_copy = matches!(
            (&holdings.place, wanted),
            (Place::Wsl { distribution, .. }, Place::Wsl { distribution: other, .. }) if !distribution.eq_ignore_ascii_case(other)
        );
        if !is_copy {
            return Ok(true);
        }
        if is_gone.await? {
            // The container of the record has gone along with a new name. The other
            // one of two copies has its own, or none.
            let mut is_there = holdings.containers.is_empty() && holdings.volume.is_none();
            for made in holdings.containers.values() {
                let found = engine.container(&made.id).await;
                is_there |= found.map_err(|fault| fault.failure("look for the container of the service"))?.is_some();
            }
            if !is_there {
                remarks.push(not_the_same(&context.name, &holdings.place, wanted));
            }
            return Ok(true);
        }
    }
    if service.is_deleted()? && holdings.containers.is_empty() && holdings.network_id.is_none() {
        return Ok(false);
    }
    let refused = |why: String| {
        Failure::new(
            "conflict",
            format!(
                "service {} is registered on {} and not on {}: {why}; to change the engine, use vm delete first: its data volume stays in the old one and is not moved",
                context.name,
                Reach::Place(holdings.place.clone()),
                Reach::Place(wanted.clone())
            ),
        )
    };
    // Requirement 15.11: only a reset or a delete may start it.
    if let Place::Wsl { distribution, .. } = &holdings.place {
        let told = |failure: Failure| refused(failure.message);
        if context.engines.windows.is_gone(&holdings.place).await.map_err(told)? {
            return Err(Failure::new(
                "conflict",
                format!(
                    "service {0} was registered in the distribution {distribution}, which is gone, and so are its container and data unless it has another name now; use vm delete --profile {0} first",
                    context.name
                ),
            ));
        }
        if context.engines.is_off(&holdings.place).await.map_err(told)? {
            return Err(refused(format!("the distribution {distribution} is off, so that nobody can look for its container and data")));
        }
    }
    // Requirement 12.4, as for the engine that is chosen.
    if context.engines.would_start(&holdings.place).await.map_err(|failure| refused(failure.message))? {
        return Err(refused(format!(
            "the first one is off, and vm apply does not start it to look for its container and data; start it first, for example with docker --host {} version",
            holdings.place
        )));
    }
    let (engine, _) = wake::reach(context).await.map_err(|failure| refused(failure.message))?;
    let volume = engine.volume(&service.names().name(&Object::Volume)).await;
    let volume = volume.map_err(|fault| refused(fault.failure("find the data volume").message))?;
    let containers = objects::own(&engine, service).await.map_err(|failure| refused(failure.message))?;
    if volume.is_some() || !containers.is_empty() {
        return Err(refused("its container or its data is there".into()));
    }
    Ok(false)
}
fn not_the_same(service: &str, first: &Place, wanted: &Place) -> String {
    let named = |place: &Place| match place {
        Place::Wsl { distribution, .. } => format!("the distribution {distribution}"),
        place => Reach::Place(place.clone()).to_string(),
    };
    let (first, wanted) = (named(first), named(wanted));
    format!(
        "{first}, where service {service} was registered, is gone, and nothing shows that {wanted} is the same one under another name: the service goes on with what {wanted} has of it, and if they are two, what was written in {first} since the copy was made is gone"
    )
}
/// What Hamn built for the services of this home in this engine. Records that
/// cannot be read tell of none, and then the image stays.
fn built_images(store: &Store, name: &str, engine_id: &str) -> Result<Vec<Ours>> {
    let mut names = store.services()?;
    // After an interrupted registration it is none of them.
    names.extend((!names.iter().any(|there| there == name)).then(|| name.to_owned()));
    let mut built = Vec::new();
    for name in &names {
        let service = store.service(name)?;
        let holdings = service.recorded().ok().flatten().filter(|holdings| holdings.engine_id == engine_id);
        for id in holdings.map(|holdings| holdings.built_images).unwrap_or_default() {
            built.extend(service.names().image_tag(&id).map(|tag| Ours { id, tag }));
        }
    }
    Ok(built)
}
/// For `Told::left`: nobody else says it, whatever becomes of the registration.
fn gone(service: Service<'_>, container: &Container, what: &str) -> String {
    let name = container.name.trim_start_matches('/');
    format!("container {name}, which an earlier registration of service {} left, {what}, with the files that were only in it", service.name)
}
fn first_holdings(store: &Store, place: Place, engine_id: String) -> Holdings {
    Holdings {
        schema_version: 1,
        home: store.home.to_string(),
        place,
        engine_id,
        opener: None,
        volume: None,
        network_id: None,
        containers: Default::default(),
        built_images: Default::default(),
        root_disk_lost_ms: None,
        shared_kernel: None,
        isolation: None,
        not_applied: Vec::new(),
    }
}

/// The definition as it is stored, in plain values.
struct Next {
    /// config.yaml.
    text: String,
    spec: Spec,
    tag: String,
    /// `Chosen::is_ours`.
    is_ours: bool,
    size_gib: Option<u32>,
    change: Change,
    was_deleted: bool,
    /// It had a volume, and an empty one is all that it can get now, unless one is
    /// there that is not recorded.
    data_is_gone: bool,
    /// The `VOLUME`s of the image.
    volumes: Vec<String>,
}
/// What a change has to say besides its answer.
#[derive(Default)]
struct Told {
    warnings: Vec<String>,
    /// The data volume was made by this command, and not found.
    has_new_volume: bool,
    /// What stays true, and is told, also when the change fails: above all what is
    /// left in the engine and not looked for again.
    left: Vec<String>,
}
/// What the change under the registration lock needs all the way.
struct Work<'a> {
    context: &'a Context,
    openers: &'a Openers,
    engine: &'a Engine,
    /// With `--start`.
    settings: Option<Settings>,
    until: Instant,
    cancel: &'a CancellationToken,
    /// What the service kept secret until now.
    hidden: Vec<Vec<u8>>,
}
impl Work<'_> {
    fn service(&self) -> Service<'_> {
        self.context.service()
    }
    /// For standard error, also without what only the version before kept secret.
    fn report(&self, failure: &Failure) {
        switch::report(self.service(), &switch::hidden_in(&failure.message, &self.hidden));
    }
    /// `seen`: what the checks were about.
    async fn change(
        &self,
        seen: Present,
        mut definition: Definition,
        chosen: &Chosen,
        first: Holdings,
        moves: bool,
        told: &mut Told,
    ) -> Result<Value> {
        let (store, service) = (&self.context.store, self.service());
        if service.is_being_replaced()? {
            return Err(Failure::new("conflict", "another vm apply --start replaces this service"));
        }
        let registration = store.lock(LockName::Registration, Duration::from_secs(60), self.cancel).await?;
        let present = Present::read(service)?;
        if !present.is_same(&seen) {
            return Err(Failure::new(
                "conflict",
                format!("service {} was changed by another command in the meantime; nothing was written", service.name),
            ));
        }
        fits_beside(store, &definition)?;
        if !moves {
            fits_volume(service, &present, definition.number(field("data.sizeGiB")))?;
        }
        let is_left = self.settings.is_some() && replace::is_left(service)?;
        definition.set(field("stored.imageId"), &chosen.image.id).map_err(wake::not_valid)?;
        let is_new = present.definition.is_none();
        let (action, changes, change, keys) = match &present.definition {
            None => ("create", json!([]), Change::NewContainer, Vec::new()),
            Some(present) => {
                let (change, keys) = compare(present, &definition)?;
                let action = if change == Change::Same && !moves { "none" } else { "configure" };
                (action, changes(present, &definition)?, change, keys)
            }
        };
        let change = match change {
            _ if moves => Change::NewContainer,
            // The container is there: only its limits can differ.
            Change::NewContainer if !is_new && replace::takes_the_number(service, &mut definition)? => Change::Resources,
            change => change,
        };
        if change == Change::NewContainer {
            let number = Number::random(wake::random()?).root_disk();
            definition.set(field("stored.rootDisk"), &number).map_err(wake::not_valid)?;
        }
        let was = service.holdings()?;
        let had_folder = service.dir().is_dir();
        // In another engine it is there after a `vm delete`, and else `same_engine`
        // has looked for it.
        let had_data = was.as_ref().is_some_and(|holdings| holdings.volume.is_some());
        let data_is_gone = had_data && !(moves && present.is_deleted);
        let next = Next { data_is_gone, ..self.next(&definition, chosen, change, present.is_deleted)? };
        drop((present, seen));

        let lost_ms = was.as_ref().and_then(|holdings| holdings.root_disk_lost_ms);
        let replaces = !is_new && !moves && self.settings.is_some() && (change != Change::Same || is_left);
        let mut started = None;
        let changed = if is_new || moves {
            self.register(first, was.as_ref(), moves, &next, told).await.map(|()| None)
        } else {
            let changed = self.reconfigure(first.place, &next, definition, replaces, &registration, told).await;
            changed.map_err(|failure| self.with_volume(failure, was.as_ref()))
        };
        match changed.map_err(|failure| at("convert", failure))? {
            None => {}
            Some(Went::Forward(done)) => started = Some(done),
            Some(Went::Back { failure, .. }) => return Err(self.with_volume(failure, was.as_ref())),
        }
        if change == Change::NewContainer && !is_new && !moves {
            told.warnings.push(format!("{} changed, so the container is a new one: {LOST}", keys.join(", ")));
        }
        if let Some(settings) = self.settings.as_ref().filter(|_| started.is_none()) {
            let up = switch::bring_up(self.context, self.openers, Purpose::Start, settings, self.cancel).await;
            self.settled(&mut told.left).await;
            started = match up.map_err(|failure| at("start", failure)) {
                Err(failure) if is_new && !moves && failure.code == "admissionRefused" => {
                    let failure = self.take_back(failure, had_folder, &next, told).await;
                    return Err(self.with_volume(failure, was.as_ref()));
                }
                Err(failure) if action != "none" => {
                    // It is registered all the same.
                    told.left.append(&mut told.warnings);
                    told.left.extend(shown_by_inspect(&next.spec));
                    let failure = Failure {
                        message: format!("{}; service {} stays registered and stopped", failure.message, service.name),
                        ..failure
                    };
                    return Err(with_data(failure, next.size_gib.is_some()));
                }
                up => Some(up?),
            };
        } else {
            self.settled(&mut told.left).await;
        }
        self.tell_lost(lost_ms, &mut told.warnings)?;
        told.warnings.extend(shown_by_inspect(&next.spec));
        let holdings = service.holdings()?.ok_or_else(|| service.no_holdings())?;
        let mut answer = json!({
            "profile": service.name,
            "kind": "Service",
            "action": action,
            "changes": changes,
            "dryRun": false,
            "version": service.version()?,
            "engine": view::engine(&holdings),
            "notApplied": view::not_applied(&holdings),
        });
        if let Some(started) = started {
            answer["started"] = (started.launched || action != "none").into();
            answer["address"] = json!(started.address);
            started.tell_targets(&mut answer);
            told.warnings.extend(started.warnings);
        }
        Ok(answer)
    }
    fn next(&self, definition: &Definition, chosen: &Chosen, change: Change, was_deleted: bool) -> Result<Next> {
        let image = &chosen.image;
        let spec = spec::spec(definition)?;
        Ok(Next {
            text: replace::text(definition)?,
            tag: self.service().names().image_tag(&image.id).ok_or_else(|| {
                Failure::new("invalidResponse", "the Docker Engine gave the image an ID that is no digest")
            })?,
            is_ours: chosen.is_ours,
            size_gib: definition.number(field("data.sizeGiB")),
            volumes: image.volumes.clone(),
            change,
            was_deleted,
            data_is_gone: false,
            spec,
        })
    }

    /// A new service, from its tag to its config.yaml, or one that moves to this
    /// engine, stopped. The lifecycle lock is held throughout: nothing can wake
    /// it before. `was`: its holdings until now; `moves`: they are elsewhere.
    async fn register(
        &self,
        first: Holdings,
        was: Option<&Holdings>,
        moves: bool,
        next: &Next,
        told: &mut Told,
    ) -> Result<()> {
        let (context, engine, service) = (self.context, self.engine, self.service());
        let had_folder = service.dir().is_dir();
        let _lifecycle =
            context.store.lock(LockName::Lifecycle(context.name.clone()), Duration::from_secs(120), self.cancel).await?;
        let elsewhere = was.filter(|_| moves);
        let is_replaced = elsewhere.is_some_and(|other| other.place == first.place);
        if elsewhere.is_some() && service.is_registered()? {
            stopped(context, self.openers).await?;
            let other = wake::reach(context).await?.0;
            // What was made since `same_engine` has looked, and a network, which that
            // does not look for.
            let made = objects::own(&other, service).await?;
            let removed = objects::remove_all(&other, service, false, &mut told.left).await;
            let what = if removed.is_ok() { "is removed" } else { "may be removed" };
            let ran = made.iter().filter(|(container, _)| container.was_started);
            told.left.extend(ran.map(|(container, _)| gone(service, container, what)));
            removed?;
        }
        let before = service.holdings()?;
        if was.is_none() || elsewhere.is_some() {
            service.set_first_holdings(&first)?;
        } else {
            service.update_holdings(|holdings| holdings.place = first.place)?;
        }
        let (mut replaces, mut sweeps, mut tags, mut earlier) = (false, false, false, Vec::new());
        let made = async {
            // What an interrupted registration or `vm delete --forget` left, which
            // can run.
            wake::clean(context, GRACE, Duration::from_secs(40), Probes::Remove).await?;
            if service.is_registered()? {
                service.settle()?;
            } else {
                // Of a `vm delete` that was interrupted: it leads to nothing.
                service.forget_replacement()?;
            }
            let site = wake::site(context).await?;
            self.fits(&site, &next.spec).await?;
            earlier = objects::own(engine, service).await?;
            let there = self.tagged(next).await?;
            tags = there.as_ref().is_none_or(|there| there.id != next.spec.image_id);
            // Before the sweep: an earlier tag can be the last name of this image.
            self.tag(next, there).await?;
            sweeps = true;
            objects::sweep(engine, service, Some(&next.spec), &mut told.left).await?;
            replaces = true;
            self.make(&site, next, told).await?;
            wake::isolated(service, &site).await?;
            if self.cancel.is_cancelled() {
                return Err(Failure::new("cancelled", "nothing was registered"));
            }
            service.set_config(&next.text)?;
            service.set_deleted(false)
        }
        .await;
        // A probe of this service has its names, so the lock is not given back
        // before.
        let _ = tokio::time::timeout(PROBES, wake::made(context)).await;
        let Err(failure) = made else {
            // Nothing is lost with one that never ran, as after a killed `vm apply`.
            let ran = earlier.iter().filter(|(one, number)| one.was_started && *number != next.spec.number);
            told.left.extend(ran.map(|(container, _)| gone(service, container, "is removed")));
            if let Some(elsewhere) = elsewhere.filter(|other| next.was_deleted && other.volume.is_some()) {
                let (name, volume) = (service.name, service.names().name(&Object::Volume));
                let place = Reach::Place(elsewhere.place.clone());
                let has_found = next.size_gib.is_some() && !told.has_new_volume;
                told.warnings.extend(if !is_replaced {
                    Some(match context.engines.windows.is_gone(&elsewhere.place).await {
                        Ok(true) => {
                            let gone = format!("the data of service {name} are gone with the distribution of {place}, unless that has another name now");
                            if has_found {
                                format!("{gone}: whether they are in the volume that the service uses now is not known")
                            } else {
                                format!("{gone}, and the service begins without them")
                            }
                        }
                        Ok(false) => format!("the data of service {name} was not moved: volume {volume} stays in {place}, and vm delete --purge does not remove it there"),
                        Err(failure) => format!(
                            "the data of service {name} was not moved: volume {volume} may be in {place}, and vm delete --purge does not remove it there; whether its distribution is still installed is not known: {}",
                            failure.message
                        ),
                    })
                } else if next.size_gib.is_none() {
                    Some(format!("{place} is another engine than before vm delete: the earlier data of service {name} were in volume {volume} of the first one, and whether this one has it was not looked for, since the definition has no data"))
                } else if has_found {
                    // `make` has said that the volume was there: only the ID differs.
                    None
                } else {
                    Some(format!("{place} is another engine than before vm delete and does not have the earlier data of service {name}: they were in volume {volume} of the first one"))
                });
            }
            return Ok(());
        };
        let undone = async {
            let (known, within) = ([next.spec.number.clone()], Duration::from_secs(40));
            let there = match objects::quiet(engine, service, &known, Probes::Remove, GRACE, within).await {
                Ok(_) => objects::own(engine, service).await,
                Err(fault) => Err(fault.failure("stop what was made")),
            };
            // The sweep can have failed after them, or the engine since then.
            let (is_there, removed) = match &there {
                Ok(there) => (there.iter().map(|(container, _)| container.id.as_str()).collect(), "is removed"),
                Err(_) => (Vec::new(), "may be removed"),
            };
            let lost = earlier.iter().filter(|(container, _)| sweeps && !is_there.contains(&container.id.as_str()));
            told.left.extend(lost.map(|(container, _)| gone(service, container, removed)));
            let there = there?;
            if replaces {
                return objects::remove_all(engine, service, false, &mut told.left).await;
            }
            // At most the tag was made. What else is there is of an earlier
            // registration, and its files outside the data volume are only there.
            if tags {
                objects::untag(engine, service, &next.tag, &mut told.left).await?;
            }
            told.left.extend(there.into_iter().map(|(container, _)| {
                let name = container.name.trim_start_matches('/');
                format!("container {name}, which an earlier registration of service {} left, is stopped and stays", service.name)
            }));
            Ok(())
        }
        .await;
        if undone.is_ok() && failure.code == "admissionRefused" {
            wake::forget_helper(context, engine).await;
        }
        let failure = self.with_volume(failure, was);
        let volume = service.holdings()?.and_then(|holdings| holdings.volume);
        // Whatever became of the rest: it leads to the data of the service.
        if let Some(before) = before.filter(|_| elsewhere.is_some()) {
            service.set_first_holdings(&before)?;
        } else if undone.is_ok() && !had_folder && volume.is_none() {
            service.remove_all()?;
        }
        Err(match undone {
            Ok(()) => failure,
            Err(left) => {
                Failure { message: format!("{}; what was made is still there: {}", failure.message, left.message), ..failure }
            }
        })
    }

    /// A service that is there, in its engine. Without `replaces` it has to be
    /// stopped, unless nothing changes. On failure the engine has what it had,
    /// and maybe a new data volume.
    async fn reconfigure(
        &self,
        place: Place,
        next: &Next,
        definition: Definition,
        replaces: bool,
        registration: &crate::private_files::Lock,
        told: &mut Told,
    ) -> Result<Option<Went>> {
        let (context, engine, service) = (self.context, self.engine, self.service());
        let before = service.version()?;
        let not_applied = service.holdings()?.map(|holdings| holdings.not_applied).unwrap_or_default();
        // Another address of the same engine.
        service.update_holdings(|holdings| holdings.place = place)?;
        // Before the sweep: an earlier tag can be the last name of this image.
        self.tag(next, self.tagged(next).await?).await?;
        objects::sweep(engine, service, Some(&next.spec), &mut told.left).await?;
        if next.change == Change::Same && !replaces {
            return Ok(None);
        }
        let changed = async {
            // The run of a wake gives it back once the service answers, so the
            // present version does its work meanwhile; one that sleeps wakes
            // after it.
            let lifecycle = LockName::Lifecycle(context.name.clone());
            let lifecycle = context.store.lock(lifecycle, Duration::from_secs(120), self.cancel).await?;
            if !replaces {
                stopped(context, self.openers).await?;
                if objects::own(engine, service).await?.iter().any(|(container, _)| container.running) {
                    return Err(not_stopped(service.name));
                }
            }
            let made = async {
                let site = wake::site(context).await?;
                self.make(&site, next, told).await.map(|()| site)
            };
            let site = made.await;
            let _ = tokio::time::timeout(PROBES, wake::made(context)).await;
            let site = site?;
            if self.cancel.is_cancelled() {
                return Err(Failure::new("cancelled", "nothing was changed"));
            }
            let Some(settings) = self.settings.as_ref().filter(|_| replaces) else {
                // What answered is the version to go back to, and with another
                // config.yaml nothing would tell that it has.
                service.settle()?;
                return service.set_config(&next.text).map(|()| None);
            };
            drop(lifecycle);
            let went = replace::replace(
                context, self.openers, &site, definition, settings, registration, self.until, self.cancel,
            );
            went.await.map(Some).map_err(|failure| at("stop", failure))
        }
        .await;
        // The old container after a change, the new one after a failure: what
        // neither config.yaml nor a replacement names.
        if let Err(failure) = objects::sweep(engine, service, None, &mut told.left).await {
            self.report(&failure);
        }
        // A new container was made with other limits than the one that stays.
        if !matches!(changed, Ok(None | Some(Went::Forward(_)))) && !service.version().is_ok_and(|now| now != before) {
            let put_back = service.update_holdings(|holdings| holdings.not_applied = not_applied);
            if let Err(failure) = put_back {
                self.report(&failure);
            }
        }
        changed
    }
    /// The image that has the tag of `next` until now.
    async fn tagged(&self, next: &Next) -> Result<Option<Image>> {
        self.engine.image(&next.tag).await.map_err(|fault| fault.failure("look for the tag of the image"))
    }
    /// Written down first: a tag without the record would keep the image for ever.
    async fn tag(&self, next: &Next, there: Option<Image>) -> Result<()> {
        let id = &next.spec.image_id;
        self.service().update_holdings(|holdings| match next.is_ours {
            true => drop(holdings.built_images.insert(id.clone())),
            false => drop(holdings.built_images.remove(id)),
        })?;
        let tagging = |fault: Fault| fault.failure("tag the image");
        // Left by a sweep that was killed. It goes with its tag, and without one
        // nobody would remove it.
        if let Some(empty) = there.filter(|there| there.is_empty_of_hamn && there.id != *id) {
            match self.engine.remove_empty(&empty).await {
                // The user needs it, for a container or by another name.
                Ok(()) | Err(Fault::Refused { status: 409, .. }) => {}
                Err(fault) => return Err(tagging(fault)),
            }
        }
        self.engine.tag(id, &next.tag).await.map_err(tagging)
    }
    /// The volume and the container of `next`, when it needs a new one. Lifecycle
    /// lock held, since what looks for a network or at the kernel has the names
    /// of the helpers of a wake.
    async fn make(&self, site: &Site, next: &Next, told: &mut Told) -> Result<()> {
        let service = self.service();
        if next.change != Change::NewContainer {
            return Ok(());
        }
        let warnings = &mut told.warnings;
        let name = service.names().name(&Object::Volume);
        if let Some(size_gib) = next.size_gib {
            let volume = objects::register_volume(&site.engine, service, size_gib).await?;
            told.has_new_volume = volume == Volume::New;
            // Another size got this far only when no registration settled it.
            service.update_holdings(|holdings| {
                if let Some(volume) = &mut holdings.volume {
                    volume.size_gib = size_gib;
                }
            })?;
            warnings.extend(match volume {
                Volume::New if next.data_is_gone => Some(format!(
                    "nothing was left of the data of service {}: it begins with an empty data volume, {name}", service.name
                )),
                Volume::New => Some(format!("the data volume {name} is new; data.sizeGiB is fixed until vm delete --purge")),
                Volume::Adopted => {
                    Some(format!("the data volume {name} was there from an earlier registration, and its contents are used"))
                }
                Volume::Same if next.was_deleted => {
                    Some(format!("the data volume {name} was kept by vm delete, and its contents are used again"))
                }
                Volume::Same => None,
            });
        } else if service.holdings()?.is_some_and(|holdings| holdings.volume.is_some()) {
            warnings.push(format!("the data volume {name} stays and is not used: the definition has no data"));
        }
        objects::create(site, service, &next.spec).await?;
        warnings.extend(unkept(&next.volumes, &next.spec));
        if !next.spec.connects.is_empty() {
            warnings.push(format!(
                "service {} cannot reach 169.254.169.254, where a cloud has its metadata, since it uses connects", service.name
            ));
        }
        if site.kernel.here && !site.described.info.rootless {
            warnings.push(format!(
                "every user and program of this computer can connect to the container of service {} by its IP address, also without listen",
                service.name
            ));
        }
        // On Windows that is so of every engine.
        if !site.kernel.here && service.store.system == System::Linux {
            warnings.push(
                "the Docker Engine does not run on the kernel of this computer, but in a VM or on another one; its memory is what counts".into(),
            );
        }
        match probe::reaches_loopback(&site.engine, service, &site.helper).await {
            Ok(false) => {}
            Ok(true) => warnings.push(
                "containers of this Docker Engine reach programs that listen on 127.0.0.1 of this computer, and so does this service".into(),
            ),
            Err(failure) => warnings.push(format!(
                "whether the service reaches programs on 127.0.0.1 of this computer is not known: {}", failure.message
            )),
        }
        Ok(())
    }
    /// Whether a service that is not registered has room, before anything but its
    /// records is made (requirement 3.1). Lifecycle lock held.
    async fn fits(&self, site: &Site, spec: &Spec) -> Result<()> {
        let service = self.service();
        let Some(settings) = self.settings.as_ref().filter(|_| !matches!(service.is_registered(), Ok(true))) else {
            return Ok(());
        };
        let judged = admission::look_alone(&self.context.engines, service, site, spec, &settings.limits).await?;
        judged.map(drop).map_err(|refusal| not_registered(service.name, refusal))
    }
    /// After a first start that was refused, though `fits` had found room: takes
    /// away what this registration made, a volume only when it made that too, and
    /// says in the failure what became of it. Nothing goes that ever ran: a
    /// connection or a `vm start` can have come before the address was closed, and
    /// its data are the user's then. A service that was deleted before, or that
    /// keeps a volume, is as after `vm delete`.
    async fn take_back(&self, failure: Failure, had_folder: bool, next: &Next, told: &mut Told) -> Failure {
        let (context, engine, service) = (self.context, self.engine, self.service());
        let mut is_begun = false;
        let done = async {
            let never = CancellationToken::new();
            let lifecycle = LockName::Lifecycle(context.name.clone());
            let _lifecycle = context.store.lock(lifecycle, Duration::from_secs(60), &never).await?;
            let is_open = replace::state(context, self.openers).await? != Before::Stopped;
            let has_run = objects::own(engine, service).await?.iter().any(|(container, _)| container.was_started);
            if is_open || has_run {
                return Err(Failure::new("conflict", "it was started in the meantime"));
            }
            // First, so that nothing can start what is half gone.
            service.set_deleted(true)?;
            is_begun = true;
            wake::clean(context, GRACE, Duration::from_secs(40), Probes::Remove).await?;
            objects::remove_all(engine, service, told.has_new_volume, &mut told.left).await?;
            service.forget_run()?;
            if !had_folder && service.holdings()?.is_none_or(|holdings| holdings.volume.is_none()) {
                service.remove_all()?;
            }
            wake::forget_helper(context, engine).await;
            Result::Ok(())
        };
        let (name, done) = (service.name, done.await);
        if done.is_err() && !is_begun {
            told.left.append(&mut told.warnings);
            told.left.extend(shown_by_inspect(&next.spec));
        }
        let is_there = done.is_err();
        let what = match done {
            Ok(()) => format!("service {name} was not registered, and what was made for it is removed"),
            Err(why) if is_begun => format!(
                "service {name} is deleted, but not all that was made for it is removed: {}; vm delete --profile {name} does the rest",
                why.message
            ),
            Err(why) => format!("service {name} stays registered: {}", why.message),
        };
        with_data(Failure { message: format!("{}; {what}", failure.message), ..failure }, is_there && next.size_gib.is_some())
    }

    /// Ends a replacement whose version has answered, and removes what only that
    /// named, also a container that a killed `vm apply` had asked for and the
    /// engine makes late. Under the lock that is held; `commands::start` would
    /// wait for it.
    async fn settled(&self, left: &mut Vec<String>) {
        let service = self.service();
        let work = async {
            if service.settle()?.is_none() { objects::sweep(self.engine, service, None, left).await } else { Ok(()) }
        };
        if let Err(failure) = work.await {
            self.report(&failure);
        }
    }
    /// A loss of before is told until this registration; one of its own start
    /// is told now and stays in `vm status`.
    fn tell_lost(&self, before: Option<i64>, warnings: &mut Vec<String>) -> Result<()> {
        let service = self.service();
        let now = service.holdings()?.and_then(|holdings| holdings.root_disk_lost_ms);
        if now != before {
            warnings.push(format!("the container of service {} was gone and was made again: {LOST}", service.name));
        } else if before.is_some() {
            service.update_holdings(|holdings| holdings.root_disk_lost_ms = None)?;
        }
        Ok(())
    }
    /// Names a volume that this command has made or found.
    fn with_volume(&self, failure: Failure, was: Option<&Holdings>) -> Failure {
        let service = self.service();
        let known = |holdings: &Holdings| holdings.volume.as_ref().map(|volume| volume.value.clone());
        match service.holdings() {
            Ok(Some(holdings)) if known(&holdings).is_some() && was.and_then(known) != known(&holdings) => {
                let name = service.names().name(&Object::Volume);
                let place = Reach::Place(holdings.place);
                Failure { message: format!("{}; the data volume {name} stays in {place}", failure.message), ..failure }
            }
            _ => failure,
        }
    }
}
/// Requirement 7.10, for a container that is made: the `volumes` of its image that
/// `data` does not hold, and what makes the next one (row 12.18). The engine gives a
/// folder below that of `data` a volume of its own.
pub fn unkept(volumes: &[String], spec: &Spec) -> impl Iterator<Item = String> {
    let is_lost = |folder: &&String| spec.data_mount.as_ref().is_none_or(|mount| Path::new(folder) != Path::new(mount));
    volumes.iter().filter(is_lost).map(|folder| {
        // The path comes from the image and goes to a terminal.
        let shown = if folder.bytes().all(|byte| (b' '..0x7f).contains(&byte)) { folder } else { "a folder" };
        format!(
            "the image keeps data in {shown} (VOLUME), which is lost with the container: when image, rootGiB, env, secretEnv, command, args, connects or the place of data changes, and at vm reset and vm delete; set data.mountPoint to keep it"
        )
    })
}
/// Requirement 6.7, whatever the registration changes.
pub fn shown_by_inspect(spec: &Spec) -> Option<String> {
    let told = "everyone who can use the Docker Engine can read the values of env and secretEnv with docker inspect";
    (!spec.env.is_empty()).then(|| told.into())
}
pub const LOST: &str = "every file written outside the data volume is lost";

/// Whether data can have been written that nothing takes back.
fn with_data(mut failure: Failure, has_data: bool) -> Failure {
    failure.details.as_mut().expect("`at` makes them")["dataDiskNotRolledBack"] = has_data.into();
    failure
}

#[cfg(test)]
#[path = "apply_tests.rs"]
mod tests;
