//! One run of a service in the engine, step by step (design 17.3): prepare,
//! promise, start, connect the inner helper, stop, clean. Each step is one
//! function that may be dropped at any await: what it left is found by name,
//! and `clean` puts it right. Only a helper that is being made has no name yet,
//! so the end of a run waits for it first, see `made`. When a step runs is
//! `driver`'s decision.
use super::{
    admission::{self, Promise},
    engine::{Attached, Described, Engine, Engines, Fault, Reach},
    helper_image::{self, HelperImage},
    helper_kit,
    mesh::Mesh,
    objects::{self, Found, GRACE, Probes},
    output::{self, Output},
    policy::{
        self, Definition, Host,
        addresses::link_local,
        engine::Architecture,
        identity::{Number, Object},
        system::System,
    },
    probe::{self, Site},
    relay::Relay,
    spec::{self, Spec},
    store::{LockName, Passed, Place, Record, Replacement, Service, Store},
    switch, wsl,
};
use crate::{
    build_text::patterns,
    docker_context,
    model::{Failure, Result},
};
use bollard::models::{ContainerCreateBody, HostConfig, HostConfigLogConfig};
use serde_json::Value;
use std::{net::Ipv4Addr, sync::Arc, time::Duration};
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};

/// What every step needs. Cheap to clone.
#[derive(Clone)]
pub struct Context {
    pub store: Arc<Store>,
    pub engines: Engines,
    pub mesh: Mesh,
    pub name: String,
    /// Helpers that an engine was asked to make, probes to their removal, and the
    /// start of the service. It goes on when the step that asked is dropped, and
    /// finds no name for them, and no service that runs, before it is done.
    pub making: TaskTracker,
}
impl Context {
    pub fn service(&self) -> Service<'_> {
        Service { store: &self.store, name: &self.name }
    }
}

/// Ready to be judged: everything exists, nothing runs.
pub struct Prepared {
    pub spec: Spec,
    pub site: Site,
    /// Its ID.
    pub container: String,
    /// Under what other containers were seen to be kept out of its network.
    pub isolation: Passed,
    /// What no output of it may show (`build_text::patterns`), of the definition that
    /// `spec` is from: that of the file can be gone or another one by then. While it
    /// replaces a version, also of that one, whose values its data can have.
    pub secrets: Vec<Vec<u8>>,
}

/// How the service ended by itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ended {
    pub code: i64,
    pub signal: Option<i32>,
    pub out_of_memory: Option<bool>,
}
#[derive(Debug)]
pub enum Watched {
    Ended(Ended),
    /// The engine does not say any more.
    Lost(String),
}

/// The recorded engine of the service, once it has said that it is that one.
/// The only way from a record to an engine: another one at the same address
/// would call everything stopped that still runs in the first (requirement
/// 13.23).
pub async fn reach(context: &Context) -> Result<(Engine, Described)> {
    let holdings =
        context.service().holdings()?.ok_or_else(|| context.service().no_holdings())?;
    let mut engine = context.engines.engine(&holdings.place)?;
    engine.making = context.making.clone();
    let described = engine.describe().await.map_err(|fault| fault.failure("ask the engine what it is"))?;
    if described.id != holdings.engine_id {
        return Err(Failure::new(
            "conflict",
            format!(
                "{} is another one than service {} was registered on; its container may still run there",
                Reach::Place(holdings.place),
                context.name
            ),
        ));
    }
    Ok((engine, described))
}
/// `reach`, the helper image and the kernel. Lifecycle lock held: the kernel
/// may need a probe.
pub async fn site(context: &Context) -> Result<Site> {
    let (engine, described) = reach(context).await?;
    let helper = helper(context, &engine, &described).await?;
    let kernel = probe::kernel(&engine, context.service(), &helper).await?;
    Ok(Site { engine, described, helper, kernel })
}
/// The ID of the helper image, loaded when absent, under `LockName::Helper`.
async fn helper(context: &Context, engine: &Engine, described: &Described) -> Result<String> {
    let image = image(kit(described.info.architecture))?;
    let within = Duration::from_secs(120);
    let _one = context.store.lock(LockName::Helper, within, &CancellationToken::new()).await?;
    let repository = context.store.home.helper_repository();
    tokio::time::timeout(within, image.ensure(engine.docker(), &repository)).await.unwrap_or_else(|_| {
        Err(Failure::new(
            "outcomeUnknown",
            format!("the Docker Engine did not finish loading the connection helper in {} s", within.as_secs()),
        ))
    })
}
/// After the last service of this home: takes its name from the helper image,
/// which goes unless another home has given it a name too. Registration lock held.
/// A name that stays is no failure, and one that somebody has given to another
/// image is not ours: the engine would remove that image with its last name.
pub async fn forget_helper(context: &Context, engine: &Engine) {
    let is_there = |name: &String| context.store.service(name).and_then(|service| service.is_registered()).unwrap_or(true);
    if context.store.services().is_ok_and(|names| names.iter().any(is_there)) {
        return;
    }
    let left = async {
        let architecture = engine.describe().await.map_err(|fault| fault.failure("ask the engine what it is"))?;
        let image = image(kit(architecture.info.architecture))?;
        let wait = Duration::from_secs(5);
        let _one = context.store.lock(LockName::Helper, wait, &CancellationToken::new()).await?;
        let tag = format!("{}:{}", context.store.home.helper_repository(), image.tag());
        let removed = async {
            match engine.image(&tag).await? {
                Some(there) if image.ids().contains(&there.id) => engine.untag(&tag).await,
                _ => Ok(()),
            }
        };
        removed.await.map_err(|fault| fault.failure("remove the image of the helper"))
    };
    if let Err(failure) = left.await {
        crate::query_process::report(failure.message);
    }
}
fn kit(architecture: Architecture) -> helper_kit::Architecture {
    match architecture {
        Architecture::Amd64 => helper_kit::Architecture::Amd64,
        Architecture::Arm64 => helper_kit::Architecture::Arm64,
    }
}
#[cfg(any(not(test), helper_kit))]
fn image(architecture: helper_kit::Architecture) -> Result<HelperImage> {
    helper_image::embedded(architecture)
}
/// The fake engine takes any program, and a build of the tests has no kit.
#[cfg(all(test, not(helper_kit)))]
fn image(architecture: helper_kit::Architecture) -> Result<HelperImage> {
    Ok(helper_image::fixture(architecture))
}

/// What came of `prepare`.
pub enum Ready {
    Prepared(Arc<Prepared>),
    /// Windows has no memory for it, and nothing was started to find that out.
    Refused { idle_ms: u64, refusal: Value },
}
/// How long the engine of a distribution has that was just started for it, and
/// that of one which was on: another service may have started it a moment ago.
const STARTING: Duration = Duration::from_secs(60);
const ON: Duration = Duration::from_secs(20);

/// Until the engine of a distribution listens, which starts one that is off.
/// Every other engine: at once.
pub async fn listens(engines: &Engines, place: &Place, was_off: bool) -> Result<()> {
    let Place::Wsl { .. } = place else { return Ok(()) };
    let listens = engines.engine(place)?.listens(if was_off { STARTING } else { ON }).await;
    listens.map_err(|fault| fault.failure("wait for the engine"))
}
/// The same for `vm reset` and `vm delete`, which cannot do without the engine
/// (requirement 15.11). What the user has to hear of it.
pub async fn turned_on(engines: &Engines, place: &Place, cancel: &CancellationToken) -> Result<Option<String>> {
    let Place::Wsl { distribution, .. } = place else { return Ok(None) };
    let was_off = engines.is_off(place).await?;
    let told = was_off.then(|| wsl::was_started(distribution));
    let listens = tokio::select! {
        listens = listens(engines, place, was_off) => listens,
        () = cancel.cancelled() => Err(Failure::new("cancelled", format!("cancelled while the engine in the distribution {distribution} was waited for"))),
    };
    listens.map_err(|failure| match &told {
        Some(told) => Failure { message: format!("{}; {told}", failure.message), ..failure },
        None => failure,
    })?;
    Ok(told)
}

/// Everything up to the judgement (design 17.8, each wake). Lifecycle lock
/// held. No limit of its own but those of the calls: the image of the helper
/// may have to be loaded, and a distribution may have to start.
pub async fn prepare(context: &Context) -> Result<Ready> {
    let service = context.service();
    let (definition, spec) = stored(service)?.ok_or_else(|| Failure::new("notFound", "not registered"))?;
    let mut secrets = patterns(spec::secrets(&definition));
    secrets.extend(switch::secrets_of(service));
    drop(definition);
    let place = service.holdings()?.map(|holdings| holdings.place);
    let was_off = match &place {
        Some(place) => context.engines.is_off(place).await?,
        None => false,
    };
    let listens = async || match &place {
        Some(place) => listens(&context.engines, place, was_off).await,
        None => Ok(()),
    };
    if !was_off {
        listens().await?;
    }
    let sweep = || clean(context, GRACE, Duration::from_secs(40), Probes::Remove);
    sweep().await?;
    if let Err(refusal) = admission::first_look(&context.engines.windows, service, &spec, Some(0))? {
        return Ok(Ready::Refused { idle_ms: spec.idle_ms, refusal });
    }
    if was_off {
        listens().await?;
        // The first one had nobody to ask.
        sweep().await?;
    }
    let mut again = true;
    loop {
        let made = async {
            let site = site(context).await?;
            let container = objects::ensure(&site, service, &spec).await?.id;
            let isolation = isolated(service, &site).await?;
            let secrets = secrets.clone();
            Ok(Ready::Prepared(Arc::new(Prepared { spec: spec.clone(), site, container, isolation, secrets })))
        }
        .await;
        match made {
            Err(Failure { code, .. }) if code == "notFound" && std::mem::take(&mut again) => {}
            // The engine has been given them, and can repeat them.
            made => {
                return made.map_err(|failure| Failure {
                    message: switch::hidden_in(&failure.message, &secrets),
                    ..failure
                });
            }
        }
    }
}
/// The definition, and the settings from the same bytes of config.yaml.
pub fn stored(service: Service<'_>) -> Result<Option<(Definition, Spec)>> {
    loop {
        let (Some(spec), Some(definition)) = (service.spec()?, service.definition()?) else { return Ok(None) };
        // A command can put another one in its place at any moment.
        if service.version()?.as_ref() == Some(&spec.version) {
            return Ok(Some((definition, spec)));
        }
    }
}
/// The present conditions, under which other containers are kept out of the
/// network of the service (requirement 13.27). Compares them with those of the
/// last pass and tries it only when they differ. Lifecycle lock held; after
/// `objects::ensure` or `objects::create`, which make the network. Everything
/// but `Ok` refuses the service: nothing of it may be started then.
pub async fn isolated(service: Service<'_>, site: &Site) -> Result<Passed> {
    let holdings = service.holdings()?.ok_or_else(|| service.no_holdings())?;
    let id = holdings.network_id.clone().unwrap_or_default();
    let network = site
        .engine
        .network(&id)
        .await
        .map_err(|fault| fault.failure("find the network"))?
        .ok_or_else(|| Failure::new("notFound", "the network"))?;
    let now = probe::conditions(&site.engine, &site.described, &network, &site.kernel.boot_id).await;
    if let Some(passed) = holdings.isolation {
        if now.as_ref().ok() == Some(&passed) {
            return Ok(passed);
        }
        // Before it is tried: the old conditions can come back after a refusal.
        service.update_holdings(|holdings| holdings.isolation = None)?;
    }
    let now = now?;
    probe::isolation(&site.engine, service, &site.helper, &network).await?;
    service.update_holdings(|holdings| holdings.isolation = Some(now.clone()))?;
    Ok(now)
}

/// `Ok(Err(refusal))`: does not fit. The on-record exists after `Ok(Ok(_))`.
pub async fn admit(context: &Context, prepared: &Prepared) -> Result<std::result::Result<Promise, Value>> {
    admission::promise(&context.engines, context.service(), &prepared.site, &prepared.spec).await
}

/// Outer helper, then the service; returns when the engine says that it runs,
/// and only then lets go of the promise. `watched` hears of its end once, unless
/// what this gives is dropped before: an engine can owe that answer for ever.
/// `output` has what it prints before it is started, and also after a failure.
pub async fn start(
    context: &Context,
    prepared: &Prepared,
    mut promise: Promise,
    relay: &Relay,
    output: &output::Shared,
    watched: impl FnOnce(Watched) + Send + 'static,
) -> Result<AbortOnDropHandle<()>> {
    let engine = &prepared.site.engine;
    promise.keep();
    // Before each thing of the service: the memory of others and the outer
    // helper can have taken a minute.
    probe::still(engine, &prepared.isolation).await?;
    if !prepared.spec.connects.is_empty() {
        let (id, attached) = run_helper(context, prepared, Object::OuterHelper).await?;
        let ready = relay.outer(attached);
        engine.start(&id).await.map_err(|fault| fault.failure("start the outer helper"))?;
        tokio::time::timeout(Duration::from_secs(20), ready)
            .await
            .map_err(|_| "it did not open its addresses in 20 s".to_owned())
            .and_then(|answer| answer.unwrap_or_else(|_| Err("it ended".into())))
            .map_err(|reason| Failure::new("operationFailed", format!("the outer helper: {reason}")))?;
    }
    let attached = engine
        .attach(&prepared.container, false)
        .await
        .map_err(|fault| fault.failure("read the output of the service"))?;
    let logs = context.service().dir().join("logs");
    *output.lock().await = Some(Output::follow(attached, logs, prepared.secrets.clone()));
    probe::still(engine, &prepared.isolation).await?;
    let (engine, id) = (engine.clone(), prepared.container.clone());
    // The engine goes on with it when this step is dropped, and until it has done
    // it, the container does not run and cannot be stopped.
    let (asked, wanted) = (engine.clone(), id.clone());
    let started = context.making.spawn(async move { asked.start(&wanted).await }).await;
    started
        .unwrap_or_else(|error| Err(Fault::Unknown(error.to_string())))
        .map_err(|fault| fault.failure("start the service"))?;
    drop(promise);
    Ok(AbortOnDropHandle::new(tokio::spawn(async move { watched(watch(&engine, &id).await) })))
}
/// Created, attached, not started.
async fn run_helper(context: &Context, prepared: &Prepared, object: Object) -> Result<(String, Attached)> {
    let service = context.service();
    let command = helper_command(service, &prepared.spec, &prepared.container, &object)?;
    let (name, body) =
        (service.names().name(&object), helper_body(service, &prepared.site.helper, &object, command));
    let engine = prepared.site.engine.clone();
    let made = context.making.spawn(async move { engine.create(&name, body).await });
    let (id, _) = made
        .await
        .unwrap_or_else(|error| Err(Fault::Unknown(error.to_string())))
        .map_err(|fault| fault.failure("make a helper"))?;
    let attached = prepared.site.engine.attach(&id, true).await.map_err(|fault| fault.failure("attach to a helper"))?;
    Ok((id, attached))
}
/// Command, network mode and addresses: the inner helper is in the network
/// namespace of the service, the outer one beside it, with one address for each
/// target.
fn helper_command(
    service: Service<'_>,
    spec: &Spec,
    container: &str,
    object: &Object,
) -> Result<(Vec<String>, String, Vec<Ipv4Addr>)> {
    if *object == Object::InnerHelper {
        return Ok((vec!["inner".into(), spec.port.to_string()], format!("container:{container}"), Vec::new()));
    }
    let addresses = link_local(spec.connects.len()).expect("the parser allows as many").targets;
    let mut command = vec!["outer".to_owned()];
    for (target, address) in spec.connects.iter().zip(&addresses) {
        command.push(format!("{address}:{}={target}", port(service, target)?));
    }
    Ok((command, service.names().name(&Object::Network), addresses))
}
/// It may do nothing but carry connections (requirement 13.12).
fn helper_body(
    service: Service<'_>,
    image: &str,
    object: &Object,
    (command, network, addresses): (Vec<String>, String, Vec<Ipv4Addr>),
) -> ContainerCreateBody {
    ContainerCreateBody {
        image: Some(image.into()),
        cmd: Some(command),
        labels: Some(objects::labels(service, object)),
        open_stdin: Some(true),
        stdin_once: Some(true),
        attach_stdin: Some(true),
        attach_stdout: Some(true),
        attach_stderr: Some(true),
        networking_config: objects::endpoint(&network, &addresses),
        host_config: Some(HostConfig {
            network_mode: Some(network),
            auto_remove: Some(true),
            cap_drop: Some(vec!["ALL".into()]),
            security_opt: Some(vec!["no-new-privileges".into()]),
            readonly_rootfs: Some(true),
            pids_limit: Some(16),
            log_config: Some(HostConfigLogConfig { typ: Some("none".into()), config: None }),
            ..HostConfig::default()
        }),
        ..ContainerCreateBody::default()
    }
}
/// The one that a target has now; a later change of it reaches this service
/// with its next start (design 5.6).
fn port(service: Service<'_>, target: &str) -> Result<u16> {
    let spec = service.store.service(target)?.spec()?;
    Ok(spec
        .ok_or_else(|| {
            Failure::new("operationFailed", format!("{} connects to {target}, which is no service", service.name))
        })?
        .port)
}
/// Until it does not run, then why. A service that ended before the question
/// is answered the same way.
async fn watch(engine: &Engine, id: &str) -> Watched {
    let lost = |fault: Fault| Watched::Lost(fault.failure("wait for the end of the service").message);
    if let Err(fault) = engine.wait(id).await {
        return lost(fault);
    }
    match engine.container(id).await {
        Ok(Some(end)) => Watched::Ended(Ended {
            code: end.exit_code,
            signal: (end.exit_code > 128).then(|| (end.exit_code - 128) as i32),
            out_of_memory: end.out_of_memory.then_some(true),
        }),
        Ok(None) => Watched::Lost("someone removed the container".into()),
        Err(fault) => lost(fault),
    }
}
/// The inner helper; its READY comes from the relay. A service that has ended
/// meanwhile is not an error here: `watched` reports it.
pub async fn connect(context: &Context, prepared: &Prepared, relay: &Relay) -> Result<()> {
    let connected = async {
        let (id, attached) = run_helper(context, prepared, Object::InnerHelper).await?;
        prepared.site.engine.start(&id).await.map_err(|fault| fault.failure("start the inner helper"))?;
        // Not before: the engine ends the attachment of a helper that it cannot
        // start, which is no helper that broke when the service has ended.
        relay.inner(attached);
        Ok(())
    }
    .await;
    if connected.is_ok() || is_off(context, prepared.site.engine.place.as_ref()).await {
        return connected;
    }
    match prepared.site.engine.container(&prepared.container).await {
        Ok(Some(service)) if !service.running => Ok(()),
        _ => connected,
    }
}
/// Off in good order: SIGTERM to the service while its connections and output
/// still flow, 3 s for what clients have to read, then the helpers; and then
/// `clean` until the engine confirms it. Also right after a `start` that failed
/// or a service that has ended by itself: what is off already is confirmed at
/// once. Ends only with success; the driver's deadline
/// drops it, or `None`: the engine cannot be reached and `stop` fired (design 17.3: a
/// logout does not wait for it). `ask`: the service never answered; the result
/// is the ports that it has open instead.
pub async fn stop(
    context: &Context,
    prepared: &Prepared,
    relay: &Relay,
    output: &output::Shared,
    ask: bool,
    stop: &CancellationToken,
) -> Option<Vec<u16>> {
    let ports = if ask { relay.ports().await } else { Vec::new() };
    // Asking the engine of a distribution that was turned off would start it.
    if !is_off(context, prepared.site.engine.place.as_ref()).await {
        let _ = prepared.site.engine.stop(&prepared.container, GRACE).await;
    }
    relay.finish(Duration::from_secs(3)).await;
    output::finish(output).await;
    confirm(context, GRACE, stop).await.then_some(ports)
}
/// Whether the engine of the service is in a distribution that is off, or that
/// cannot be asked whether it is: a request to the engine would start it.
pub async fn distribution_is_off(context: &Context) -> bool {
    let place = context.service().holdings().ok().flatten().map(|holdings| holdings.place);
    is_off(context, place.as_ref()).await
}
async fn is_off(context: &Context, place: Option<&Place>) -> bool {
    match place {
        Some(place @ Place::Wsl { .. }) => context.engines.is_off(place).await.unwrap_or(true),
        _ => false,
    }
}
/// Off now: resets every connection first, since unread bytes keep the engine
/// from ending a container.
pub async fn force(context: &Context, relay: &Relay, output: &output::Shared, stop: &CancellationToken) -> bool {
    relay.cancel().await;
    let is_off = confirm(context, Duration::ZERO, stop).await;
    if is_off {
        output::finish(output).await;
    }
    is_off
}
/// Until the engine has made each helper that a dropped step asked for, and has
/// started the service, so that they can be found; a probe is removed as well.
pub async fn made(context: &Context) {
    context.making.close();
    context.making.wait().await;
}
async fn confirm(context: &Context, grace: Duration, stop: &CancellationToken) -> bool {
    made(context).await;
    loop {
        match off(context, grace, Duration::from_secs(15), Probes::Leave).await {
            Ok(_) => return true,
            Err(failure) if failure.code == "dockerUnreachable" && stop.is_cancelled() => return false,
            Err(_) => tokio::time::sleep(Duration::from_millis(500)).await,
        }
    }
}
/// The same for a wake, `vm start`, `vm stop`, ExecStopPost and the resident
/// process: nothing of this service runs afterwards, and the on-record is gone.
/// An engine whose place is off runs nothing and is not started for this. A
/// definition or a record that cannot be read costs only its number: the
/// labels find the containers that exist. For a caller whose own run is not
/// there: a service that is on all the same had nobody to read its output, and
/// its log says so.
pub async fn clean(context: &Context, grace: Duration, within: Duration, probes: Probes) -> Result<()> {
    if off(context, grace, within, probes).await?.service_ran {
        let logs = context.service().dir().join("logs");
        output::note(&logs, "output was not received while Hamn was not running");
    }
    Ok(())
}
async fn off(context: &Context, grace: Duration, within: Duration, probes: Probes) -> Result<Found> {
    let service = context.service();
    let Some(holdings) = service.holdings()? else { return Ok(Found::default()) };
    let mut found = Found::default();
    if !context.engines.is_off(&holdings.place).await? {
        let known: Vec<Number> = [
            service.spec().ok().flatten().map(|spec| spec.number),
            service
                .read::<Replacement>(Record::Replacement)
                .ok()
                .flatten()
                .and_then(|record| Some(previous(service, &record).ok()?.number)),
        ]
        .into_iter()
        .flatten()
        .collect();
        let (engine, _) = reach(context).await?;
        found = objects::quiet(&engine, service, &known, probes, grace, within)
            .await
            .map_err(|fault| fault.failure("stop what an earlier run left"))?;
    }
    service.remove(Record::On)?;
    Ok(found)
}
/// The version that a replacement record leads back to.
pub fn previous(service: Service<'_>, record: &Replacement) -> Result<Spec> {
    let text = record.previous_config.as_bytes();
    spec::spec(&Definition::parse_stored(host(service.store), service.name, text).map_err(not_valid)?)
}

/// Whose rules the definitions of this store follow.
pub fn host(store: &Store) -> Host {
    match store.system {
        System::Linux => Host::Posix,
        System::Windows => Host::Windows,
    }
}
/// What the rules of the C core say of a definition or of services beside each
/// other.
pub fn not_valid(error: policy::Error) -> Failure {
    match error {
        policy::Error::Invalid(reason) | policy::Error::NotStorable(reason) | policy::Error::DockerVm(reason) => {
            Failure::new("configurationInvalid", reason)
        }
        policy::Error::NoMemory => Failure::new("operationFailed", "out of memory"),
    }
}
/// Of the system's generator.
pub fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    docker_context::random(&mut bytes)
        .map_err(|error| Failure::new("operationFailed", format!("no random numbers: {error}")))?;
    Ok(bytes)
}

#[cfg(test)]
#[path = "bench.rs"]
pub mod bench;
#[cfg(test)]
#[path = "wake_tests.rs"]
mod tests;
