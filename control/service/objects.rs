//! What a service has in the engine: volume, network, container, tag. Finds,
//! makes and removes them, and says what is wrong with one. Whether to do so,
//! and in which order with the records, is said in each function; which lock is
//! held is said there too. Reads and writes the holdings itself, by
//! `update_holdings`; what the engine cannot apply is told there as well.
//!
//! Ours is what `Home::owned` knows, by its name or by the ID in `Made`.
//! Everything looks at an object
//! before it stops or removes it: absent is asked for by name all the same,
//! since the engine may still make it; what is not ours is never touched.
use super::{
    clock,
    data_owner,
    engine::{Answer, Container, Engine, Fault, Image, Network, Reach},
    policy::{
        addresses::{Subnet, link_local, service_range},
        identity::{LABEL_VOLUME, Number, Object},
        resources::{Limits, NotApplied, limits},
    },
    probe::{self, Site},
    spec::Spec,
    store::{self, Made, Record, Replacement, Service},
    wake,
};
use crate::model::{Failure, Result};
use bollard::models::{
    ContainerCreateBody, EndpointIpamConfig, EndpointSettings, HostConfig, HostConfigLogConfig, Ipam, IpamConfig, Mount,
    MountType, MountVolumeOptions, NetworkCreateRequest, NetworkingConfig, RestartPolicy, RestartPolicyNameEnum,
};
use futures_util::future::join_all;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    net::Ipv4Addr,
    time::Duration,
};

/// Grace of a service container at every stop.
pub const GRACE: Duration = Duration::from_secs(10);

/// For the answer of a registration (requirement 13.16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Volume {
    /// Made now, empty.
    New,
    /// Ours by its labels, but there was no record: its contents are used.
    Adopted,
    /// The recorded one.
    Same,
}
/// The volume of the data disk, for a registration: looks by name, creates,
/// compares the label, then records value and size. One that is recorded and
/// there keeps its record; whether its size may be another is the caller's
/// question. Registration lock held, and there are holdings.
///
/// `conflict`: a volume of this name that is not ours, with the name, and the
/// `docker volume rm` for it when it has no label at all (the engine makes such
/// a one for a container whose volume is missing); or one of ours that is not the
/// recorded one of a service that is registered. `operationFailed`: that one is
/// gone. Only after a `vm delete` may another one or an empty one take its place
/// (requirement 13.16).
pub async fn register_volume(engine: &Engine, service: Service<'_>, size_gib: u32) -> Result<Volume> {
    let recorded = service.holdings()?.and_then(|holdings| holdings.volume);
    let is_settled = recorded.is_some() && service.is_registered()?;
    let name = service.names().name(&Object::Volume);
    let new: String = wake::random::<16>()?.iter().map(|byte| format!("{byte:02x}")).collect();
    let found = match data_labels(engine, service).await? {
        Some(found) => found,
        None if is_settled => return Err(no_data(service)?),
        None => {
            let mut labels = labels(service, &Object::Volume);
            labels.insert(LABEL_VOLUME.into(), new.clone());
            match engine.create_volume(&name, labels).await {
                Ok(there) => there.into_iter().collect(),
                // It can be there all the same.
                Err(fault) => {
                    data_labels(engine, service).await?.ok_or_else(|| fault.failure("make the data volume"))?
                }
            }
        }
    };
    let Some(value) = found.get(LABEL_VOLUME).filter(|_| is(service, &Object::Volume, &name, &found, false)) else {
        return Err(other_data(service, &found)?);
    };
    if recorded.is_some_and(|recorded| recorded.value == *value) {
        return Ok(Volume::Same);
    }
    if is_settled {
        return Err(other_data(service, &found)?);
    }
    let volume = store::Volume { value: value.clone(), size_gib };
    service.update_holdings(|holdings| holdings.volume = Some(volume))?;
    Ok(if *value == new { Volume::New } else { Volume::Adopted })
}
async fn data_labels(engine: &Engine, service: Service<'_>) -> Result<Option<BTreeMap<String, String>>> {
    let labels = engine.volume(&service.names().name(&Object::Volume)).await;
    let labels = labels.map_err(|fault| fault.failure("find the data volume"))?;
    Ok(labels.map(|labels| labels.into_iter().collect()))
}
/// `Ok(())` for a definition without data. A service never runs with other data
/// than its own, nor with none (requirement 13.16). Look before the engine makes
/// a container, since it makes a volume that is missing, and once more after:
/// from then on the container keeps it.
pub async fn has_data(engine: &Engine, service: Service<'_>, spec: &Spec) -> Result<()> {
    if spec.data_mount.is_none() {
        return Ok(());
    }
    let recorded = service.holdings()?.and_then(|holdings| holdings.volume);
    let Some(found) = data_labels(engine, service).await? else { return Err(no_data(service)?) };
    if recorded.is_some_and(|recorded| found.get(LABEL_VOLUME) == Some(&recorded.value)) {
        return Ok(());
    }
    Err(other_data(service, &found)?)
}
/// Its name and the address of its engine.
fn data_place(service: Service<'_>) -> Result<String> {
    let place = service.holdings()?.map(|holdings| Reach::Place(holdings.place).to_string()).unwrap_or_default();
    Ok(format!("{} in {place}", service.names().name(&Object::Volume)))
}
fn no_data(service: Service<'_>) -> Result<Failure> {
    let text = format!(
        "the data volume of service {0} is gone: {1}; {0} is not started with an empty one; to begin with an empty one, use vm delete and then vm apply",
        service.name,
        data_place(service)?
    );
    Ok(Failure::new("operationFailed", text))
}
fn other_data(service: Service<'_>, labels: &BTreeMap<String, String>) -> Result<Failure> {
    let mut text = format!("volume {} is not the data of service {}", data_place(service)?, service.name);
    if labels.is_empty() {
        let name = service.names().name(&Object::Volume);
        let docker = service.place()?.map_or_else(|| "docker".into(), |place| place.docker());
        text += &format!("; Docker makes such a one when the volume of a container is missing; to remove it: {docker} volume rm {name}");
    }
    Ok(Failure::new("conflict", text))
}
/// What the user runs from an image that `docker commit` made of the service is
/// not ours to stop, and two would write into the same files.
async fn has_one_writer(engine: &Engine, service: Service<'_>, spec: &Spec) -> Result<()> {
    if spec.data_mount.is_none() {
        return Ok(());
    }
    let volume = service.names().name(&Object::Volume);
    let recorded = service.holdings()?.map(|holdings| holdings.containers).unwrap_or_default();
    let listed = engine.containers(&service.store.home.label()).await;
    for container in listed.map_err(|fault| fault.failure("find who uses the data volume"))? {
        let is_recorded = recorded.values().any(|made| made.id == container.id);
        if container.running
            && container.volumes.iter().any(|(name, _)| *name == volume)
            && service.store.home.owned(&container.name, &container.labels, is_recorded).is_none()
        {
            let text = format!(
                "container {}, which Hamn did not make, runs with the data volume of service {}: {volume}; stop it first",
                container.name, service.name
            );
            return Err(Failure::new("conflict", text));
        }
    }
    Ok(())
}
/// Everything `spec` needs, in the order volume, network, container; makes
/// what may be made again and records it (requirement 13.10). A definition's
/// container that is missing is recorded as lost before it is made. The only
/// place that changes the limits of a container. Refuses while a copy of a
/// service of this home, which has our labels and is not ours, runs with the
/// data volume of this service, and names it. Lifecycle lock held. `notFound`,
/// and nothing else has that code: something vanished between two calls, so once
/// more from the start may do.
pub async fn ensure(site: &Site, service: Service<'_>, spec: &Spec) -> Result<Container> {
    let engine = &site.engine;
    has_data(engine, service, spec).await?;
    has_one_writer(engine, service, spec).await?;
    let network = network(site, service).await?;
    let container = match find(engine, service, &spec.number).await? {
        Some((container, true)) => container,
        Some((container, false)) => {
            finish(site, service, spec, &container).await?;
            container
        }
        None => again(site, service, spec).await?,
    };
    let abilities = &site.described.info.abilities;
    let (limits, not_applied) = limits(&spec.wanted, abilities).map_err(no_limit)?;
    let container = if container.restarts || limits.differ_from(&container.limits, abilities) {
        engine.update(&container.id, &limits).await.map_err(|fault| fault.failure("set the limits of the container"))?;
        let container = present(engine, &container.id).await?;
        if container.restarts {
            return Err(Failure::new(
                "operationFailed",
                format!(
                    "the engine would start container {0} by itself; use: docker update --restart no {0}",
                    container.name
                ),
            ));
        }
        container
    } else {
        container
    };
    kept(&limits, &container)?;
    tell(service, &not_applied)?;
    connected(engine, &network, container).await
}
/// The container of the definition is gone, and its root disk with it.
async fn again(site: &Site, service: Service<'_>, spec: &Spec) -> Result<Container> {
    let engine = &site.engine;
    if engine.image(&spec.image_id).await.map_err(|fault| fault.failure("find the image"))?.is_none() {
        return Err(Failure::new(
            "operationFailed",
            format!(
                "the container and the image {} of service {} are gone; register it again with vm apply",
                spec.image_id, service.name
            ),
        ));
    }
    service.update_holdings(|holdings| holdings.root_disk_lost_ms = Some(clock::wall_ms()))?;
    let mut left = Vec::new();
    let forgotten = forget(engine, service, &spec.number.to_string(), &mut left).await;
    left.into_iter().for_each(crate::query_process::report);
    forgotten?;
    make(site, service, spec).await
}
/// Makes the container `spec.number` without starting it: limits, network with
/// link-local addresses, volume, owner of the data folder; checks memory and
/// volume afterwards; records its ID. On failure removes it again.
/// Registration lock held, or the lifecycle lock (from `ensure`).
///
/// While the version that is registered may use the same data, the owner has to
/// wait: that version could change it between the look and the change. The
/// container is not recorded then, and the first `ensure` of the new version
/// ends the work, when nothing runs.
pub async fn create(site: &Site, service: Service<'_>, spec: &Spec) -> Result<Container> {
    has_data(&site.engine, service, spec).await?;
    network(site, service).await?;
    make(site, service, spec).await
}
/// Its network and its data volume exist: the container has their names.
async fn make(site: &Site, service: Service<'_>, spec: &Spec) -> Result<Container> {
    let engine = &site.engine;
    let (limits, not_applied) = limits(&spec.wanted, &site.described.info.abilities).map_err(no_limit)?;
    let name = service.names().name(&Object::Service(spec.number.clone()));
    let id = match engine.create(&name, body(service, spec, &limits)).await {
        Ok((id, _)) => id,
        // It can be there all the same.
        Err(fault @ Fault::Unknown(_)) => match find(engine, service, &spec.number).await? {
            Some((container, _)) => container.id,
            None => return Err(fault.failure("make the container")),
        },
        Err(fault) => return Err(fault.failure("make the container")),
    };
    let made = present(engine, &id).await;
    if let Ok(made) = &made
        && !is(service, &Object::Service(spec.number.clone()), &made.name, &made.labels, false)
    {
        return Err(Failure::new("invalidResponse", "the Docker Engine gave the ID of another container for the one that it made"));
    }
    let checked = async {
        let container = made?;
        kept(&limits, &container)?;
        if !shares_data(service, spec)? {
            finish(site, service, spec, &container).await?;
        }
        tell(service, &not_applied)?;
        Ok(container)
    }
    .await;
    if checked.is_err() {
        // The failure above says what is wrong; one that stays has our labels
        // and goes with the next `sweep`. By its name, since nobody may have seen
        // what has the ID.
        let _ = engine.remove(&name).await;
    }
    checked
}
/// Whether another version than `spec` is registered, with data as well.
fn shares_data(service: Service<'_>, spec: &Spec) -> Result<bool> {
    let present = if spec.data_mount.is_some() { service.spec()? } else { None };
    Ok(present.is_some_and(|present| present.data_mount.is_some() && present.number != spec.number))
}
/// What a new container needs before its first start. It is recorded last, so
/// that one without a record gets this again.
async fn finish(site: &Site, service: Service<'_>, spec: &Spec, container: &Container) -> Result<()> {
    has_data(&site.engine, service, spec).await?;
    if let Some(mount) = &spec.data_mount {
        data_owner::settle(&site.engine, &container.id, mount, &container.user, site.described.info.root_owner).await?;
    }
    remember(service, &spec.number, container)
}
fn body(service: Service<'_>, spec: &Spec, limits: &Limits) -> ContainerCreateBody {
    let object = Object::Service(spec.number.clone());
    let network = service.names().name(&Object::Network);
    let some = |words: &Vec<String>| (!words.is_empty()).then(|| words.clone());
    let addresses = link_local(spec.connects.len()).expect("the parser allows as many");
    let (own, hosts) = if spec.connects.is_empty() {
        (Vec::new(), None)
    } else {
        let hosts = spec.connects.iter().zip(&addresses.targets);
        (vec![addresses.service], Some(hosts.map(|(target, address)| format!("{target}:{address}")).collect()))
    };
    ContainerCreateBody {
        image: Some(spec.image_id.clone()),
        entrypoint: some(&spec.command),
        cmd: some(&spec.args),
        env: some(&spec.env),
        labels: Some(labels(service, &object)),
        networking_config: endpoint(&network, &own),
        host_config: Some(HostConfig {
            memory: Some(limits.memory),
            memory_swap: Some(limits.memory_swap),
            nano_cpus: limits.nano_cpus,
            restart_policy: Some(RestartPolicy { name: Some(RestartPolicyNameEnum::NO), maximum_retry_count: None }),
            log_config: Some(HostConfigLogConfig { typ: Some("none".into()), config: None }),
            cap_drop: Some(vec!["NET_RAW".into()]),
            network_mode: Some(network),
            extra_hosts: hosts,
            mounts: spec.data_mount.as_ref().map(|target| {
                vec![Mount {
                    typ: Some(MountType::VOLUME),
                    source: Some(service.names().name(&Object::Volume)),
                    target: Some(target.clone()),
                    // Empty at first, as the disk of macOS.
                    volume_options: Some(MountVolumeOptions { no_copy: Some(true), ..MountVolumeOptions::default() }),
                    ..Mount::default()
                }]
            }),
            ..HostConfig::default()
        }),
        ..ContainerCreateBody::default()
    }
}
/// `Names::labels` as a request has them.
pub fn labels(service: Service<'_>, object: &Object) -> HashMap<String, String> {
    service.names().labels(object).into_iter().map(|(name, value)| (name.to_owned(), value)).collect()
}
/// The link-local addresses of a container in `network`. `None` without one:
/// `NetworkMode` alone connects it.
pub fn endpoint(network: &str, addresses: &[Ipv4Addr]) -> Option<NetworkingConfig> {
    (!addresses.is_empty()).then(|| {
        let ipam = EndpointIpamConfig {
            link_local_ips: Some(addresses.iter().map(Ipv4Addr::to_string).collect()),
            ..EndpointIpamConfig::default()
        };
        let settings = EndpointSettings { ipam_config: Some(ipam), ..EndpointSettings::default() };
        NetworkingConfig { endpoints_config: Some(HashMap::from([(network.to_owned(), settings)])) }
    })
}
fn no_limit(reason: impl ToString) -> Failure {
    Failure::new("operationFailed", reason)
}
fn kept(limits: &Limits, container: &Container) -> Result<()> {
    if limits.memory_is_kept(&container.limits) {
        return Ok(());
    }
    Err(no_limit(format!("the Docker Engine did not take the memory limit of container {}", container.name)))
}
/// `Holdings::not_applied`, written only when it says something else now.
fn tell(service: Service<'_>, not_applied: &[NotApplied]) -> Result<()> {
    let shown: Vec<_> = not_applied
        .iter()
        .map(|setting| {
            let instead = match setting {
                NotApplied::Cpus { applied } => applied.map(|cpus| cpus.to_string()),
                _ => None,
            };
            (setting.key().to_owned(), instead)
        })
        .collect();
    if service.holdings()?.is_some_and(|holdings| holdings.not_applied != shown) {
        service.update_holdings(|holdings| holdings.not_applied = shown)?;
    }
    Ok(())
}
async fn present(engine: &Engine, id: &str) -> Result<Container> {
    engine
        .container(id)
        .await
        .map_err(|fault| fault.failure("look at the container"))?
        .ok_or_else(|| Failure::new("notFound", "someone removed the container"))
}
fn remember(service: Service<'_>, number: &Number, container: &Container) -> Result<()> {
    let data = service.names().name(&Object::Volume);
    let volumes = container.volumes.iter().map(|(name, _)| name).filter(|name| **name != data);
    let made = Made { id: container.id.clone(), anonymous_volumes: volumes.cloned().collect() };
    service.update_holdings(|holdings| drop(holdings.containers.insert(number.to_string(), made))).map(drop)
}
/// By its recorded ID, then by its name; and whether it is recorded, which one
/// is not that an interrupted command made.
async fn find(engine: &Engine, service: Service<'_>, number: &Number) -> Result<Option<(Container, bool)>> {
    let object = Object::Service(number.clone());
    let name = service.names().name(&object);
    let made = service.holdings()?.and_then(|mut holdings| holdings.containers.remove(&number.to_string()));
    let id = made.map(|made| made.id);
    for asked in id.iter().chain([&name]) {
        let answer = engine.container(asked).await.map_err(|fault| fault.failure("find the container"))?;
        let Some(container) = answer else { continue };
        let recorded = id.as_ref() == Some(&container.id);
        if !is(service, &object, &container.name, &container.labels, recorded) {
            return Err(foreign(&container.name).failure("find the container"));
        }
        return Ok(Some((container, recorded)));
    }
    Ok(None)
}
fn is(
    service: Service<'_>,
    object: &Object,
    name: &str,
    labels: &BTreeMap<String, String>,
    recorded: bool,
) -> bool {
    let owned = service.store.home.owned(name, labels, recorded);
    owned.is_some_and(|(owner, what)| owner == service.name && what == *object)
}
fn foreign(name: &str) -> Fault {
    Fault::Broken(format!("{name} has a name of Hamn and was not made by it; rename or remove it"))
}
/// The network of the service by its recorded ID, else one that an interrupted
/// command left, else a new one.
async fn network(site: &Site, service: Service<'_>) -> Result<Network> {
    let engine = &site.engine;
    let asked = |fault: Fault| fault.failure("find the network");
    let ours = |network: &Network| {
        is(service, &Object::Network, &network.name, &network.labels, false) && !network.ipv6
    };
    if let Some(id) = service.holdings()?.and_then(|holdings| holdings.network_id)
        && let Some(network) = engine.network(&id).await.map_err(asked)?.filter(ours)
    {
        return Ok(network);
    }
    let left = engine.networks(Some(&service.store.home.label())).await.map_err(asked)?;
    let network = match left.into_iter().find(ours) {
        Some(network) => network,
        None => new_network(site, service).await?,
    };
    service.update_holdings(|holdings| holdings.network_id = Some(network.id.clone()))?;
    Ok(network)
}
/// In a range that nothing on the engine's computer uses. The engine sees only
/// its own networks and is asked again when it still finds one in the way.
async fn new_network(site: &Site, service: Service<'_>) -> Result<Network> {
    let engine = &site.engine;
    let making = "make the network";
    let name = service.names().name(&Object::Network);
    let there = engine.networks(None).await.map_err(|fault| fault.failure(making))?;
    if there.iter().any(|network| network.name == name) {
        return Err(foreign(&name).failure(making));
    }
    let mut taken = probe::routes(engine, service, &site.helper).await?;
    taken.extend(there.iter().flat_map(|network| &network.subnets).filter_map(|subnet| Subnet::parse(subnet)));
    let seed = u64::from_ne_bytes(wake::random()?);
    for attempt in 0..16 {
        let range = service_range(Some(&taken), seed, attempt)
            .map_err(|reason| Failure::new("operationFailed", reason))?
            .to_string();
        let subnet = IpamConfig { subnet: Some(range.clone()), ..IpamConfig::default() };
        let request = NetworkCreateRequest {
            name: name.clone(),
            driver: Some("bridge".into()),
            internal: Some(false),
            enable_ipv6: Some(false),
            ipam: Some(Ipam { config: Some(vec![subnet]), ..Ipam::default() }),
            labels: Some(labels(service, &Object::Network)),
            ..NetworkCreateRequest::default()
        };
        let id = match engine.create_network(request).await {
            Ok(id) => id,
            Err(Fault::Refused { message, .. }) if message.contains("overlap") => {
                taken.extend(Subnet::parse(&range));
                continue;
            }
            Err(fault) => return Err(fault.failure(making)),
        };
        let network = engine
            .network(&id)
            .await
            .map_err(|fault| fault.failure(making))?
            .ok_or_else(|| Failure::new("notFound", "someone removed the network"))?;
        if network.ipv6 || network.subnets != [range] {
            let _ = engine.remove_network(&id).await;
            return Err(Failure::new("operationFailed", "the Docker Engine made another network than it was asked for"));
        }
        return Ok(network);
    }
    Err(Failure::new("operationFailed", "the Docker Engine finds every address range in use"))
}
/// A container without an entry of its network starts without any network and
/// without an error, so it is never started before this has looked.
async fn connected(engine: &Engine, network: &Network, container: Container) -> Result<Container> {
    let own = if container.extra_hosts.is_empty() {
        Vec::new()
    } else {
        vec![link_local(1).expect("one is allowed").service]
    };
    let is_connected = |container: &Container| {
        container
            .networks
            .get(&network.name)
            .is_some_and(|(id, addresses)| (id.is_empty() || *id == network.id) && *addresses == own)
    };
    if is_connected(&container) {
        return Ok(container);
    }
    engine
        .connect(&network.id, &container.id, &own)
        .await
        .map_err(|fault| fault.failure("connect the container to its network"))?;
    let container = present(engine, &container.id).await?;
    if is_connected(&container) {
        return Ok(container);
    }
    Err(Failure::new("operationFailed", format!("container {} has no connection to its network", container.name)))
}

/// Who runs a probe holds the lifecycle lock, so only a caller that holds it
/// may remove them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probes {
    Remove,
    /// They are left out of the success as well.
    Leave,
}
/// Stops the service containers and removes helpers, by name, by recorded ID
/// and by label, then lists again: success only when no container of ours runs
/// and no helper exists. Removes no service container. The caller is the only
/// one that starts this service now: it holds the lifecycle lock, or it is the
/// run itself (which gave the lock back at READY), or its `ExecStopPost`.
/// `known`: numbers that may still be made. `grace` is that of the service;
/// `within`: gives up with the last fault, and as after a change without an
/// answer: what it stops may still run.
pub async fn quiet(
    engine: &Engine,
    service: Service<'_>,
    known: &[Number],
    probes: Probes,
    grace: Duration,
    within: Duration,
) -> Answer<Found> {
    let mut last = Fault::Unknown(format!("the engine did not answer in {} s", within.as_secs()));
    let mut ran = None;
    let work = async {
        loop {
            match round(engine, service, known, probes, grace, &mut ran).await {
                Ok(true) => return Ok(()),
                Ok(false) => last = Fault::Unknown("something of the service still runs".into()),
                // Neither changes by asking again at once.
                Err(fault @ (Fault::Unreached(_) | Fault::Broken(_))) => return Err(fault),
                Err(fault) => last = fault,
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    match tokio::time::timeout(within, work).await {
        Ok(done) => done?,
        Err(_) => {
            return Err(match last {
                Fault::Unanswered(text) => Fault::Unknown(text),
                last => last,
            });
        }
    }
    Ok(Found { service_ran: ran.unwrap_or_default() })
}
/// `Ok(true)`: there was nothing to do. `ran`: what the first look saw.
async fn round(
    engine: &Engine,
    service: Service<'_>,
    known: &[Number],
    probes: Probes,
    grace: Duration,
    ran: &mut Option<bool>,
) -> Answer<bool> {
    let label = service.store.home.label();
    let names = service.names();
    let holdings = service.holdings().map_err(|failure| Fault::Broken(failure.message))?;
    let recorded: HashSet<_> =
        holdings.into_iter().flat_map(|holdings| holdings.containers).map(|(_, made)| made.id).collect();
    let mut there = engine.containers(&label).await?;
    // The list can be older than what the engine makes right now.
    let fixed = [
        Object::InnerHelper,
        Object::OuterHelper,
        Object::ProbeReceiver,
        Object::ProbeSender,
        Object::ProbeReader,
    ];
    let wanted = known.iter().cloned().map(Object::Service).chain(fixed);
    let mut expected: Vec<String> = wanted.map(|object| names.name(&object)).collect();
    expected.extend(recorded.iter().cloned());
    let is_it = |container: &Container, name: &String| container.id == *name || bare(&container.name) == name;
    let asked: Vec<_> = expected.iter().filter(|name| !there.iter().any(|one| is_it(one, name))).collect();
    for answer in join_all(asked.iter().map(|asked| engine.container(asked))).await {
        there.extend(answer?);
    }
    let (mut running, mut helpers, mut strangers) = (Vec::new(), Vec::new(), Vec::new());
    for container in &there {
        match service.store.home.owned(&container.name, &container.labels, recorded.contains(&container.id)) {
            Some((owner, _)) if owner != service.name => {}
            Some((_, Object::Service(_))) => {
                if container.running {
                    running.push(&container.id);
                }
            }
            Some((_, object)) if object.is_probe() && probes == Probes::Leave => {}
            Some(_) => helpers.push(&container.id),
            // Not ours, but in the way of something that is.
            None if expected.iter().any(|name| is_it(container, name)) => strangers.push(&container.name),
            None => {}
        }
    }
    ran.get_or_insert(!running.is_empty());
    let (stopped, removed) = tokio::join!(
        join_all(running.iter().map(|id| engine.stop(id, grace))),
        join_all(helpers.iter().map(|id| engine.remove(id)))
    );
    stopped.into_iter().chain(removed).collect::<Answer<()>>()?;
    let mut done = running.is_empty() && helpers.is_empty();
    if probes == Probes::Remove {
        for network in engine.networks(Some(&label)).await? {
            if is(service, &Object::ProbeNetwork, &network.name, &network.labels, false) {
                engine.remove_network(&network.id).await?;
                done = false;
            }
        }
    }
    match strangers.first() {
        Some(name) if done => Err(foreign(bare(name))),
        _ => Ok(done),
    }
}
/// The engine writes a `/` before a container's name.
fn bare(name: &str) -> &str {
    name.strip_prefix('/').unwrap_or(name)
}
/// What `quiet` found running, so that a log can say so.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub service_ran: bool,
}
/// Removes the service containers and tags that neither the definition nor the
/// replacement record names, with the recorded anonymous volumes. Refuses
/// while one of the two cannot be read. Registration lock held: a registration
/// tags its image under it, before anything names that, and has it kept as `next`.
/// `left` gets a sentence for each thing that stays in the engine and that is not
/// looked for again, also before a failure.
pub async fn sweep(engine: &Engine, service: Service<'_>, next: Option<&Spec>, left: &mut Vec<String>) -> Result<()> {
    let mut named: Vec<Spec> = service.spec()?.into_iter().chain(next.cloned()).collect();
    if let Some(record) = service.read::<Replacement>(Record::Replacement)? {
        named.push(wake::previous(service, &record)?);
    }
    discard(engine, service, &named, left).await
}
/// For delete: all containers, the network and the tags. `purge`: then also the
/// data volume, when it is the recorded one. Another one of its name stays:
/// `conflict` when it has the labels of this service, since it can be the data
/// of an earlier one; what is not ours is nobody's data here. `left` as that of
/// `sweep`.
pub async fn remove_all(engine: &Engine, service: Service<'_>, purge: bool, left: &mut Vec<String>) -> Result<()> {
    let removing = |fault: Fault| fault.failure("remove the network");
    discard(engine, service, &[], left).await?;
    for network in engine.networks(Some(&service.store.home.label())).await.map_err(removing)? {
        if is(service, &Object::Network, &network.name, &network.labels, false) {
            engine.remove_network(&network.id).await.map_err(removing)?;
        }
    }
    let Some(holdings) = service.holdings()? else { return Ok(()) };
    if holdings.network_id.is_some() {
        service.update_holdings(|holdings| holdings.network_id = None)?;
    }
    if !purge {
        return Ok(());
    }
    // Their record goes with the folder.
    for tag in holdings.built_images.iter().filter_map(|id| service.names().image_tag(id)) {
        left.push(format!(
            "the image {tag} is used by another container and stays; when nothing needs it: {} image rm {tag}",
            engine.by_hand()
        ));
    }
    let name = service.names().name(&Object::Volume);
    if let Some(labels) = data_labels(engine, service).await? {
        if holdings.volume.as_ref().is_some_and(|volume| labels.get(LABEL_VOLUME) == Some(&volume.value)) {
            engine.remove_volume(&name).await.map_err(|fault| fault.failure("remove the data volume"))?;
        } else if is(service, &Object::Volume, &name, &labels, false) {
            let place = data_place(service)?;
            return Err(Failure::new(
                "conflict",
                format!(
                    "volume {place} stays: nothing records that it is the data of service {}; to remove it: {} volume rm {name}",
                    service.name,
                    holdings.place.docker()
                ),
            ));
        }
    }
    if holdings.volume.is_some() {
        service.update_holdings(|holdings| holdings.volume = None)?;
    }
    Ok(())
}
/// What the engine has of a service without a folder: `vm delete --forget` leaves
/// it. Each with the command that removes it, in the order in which that works;
/// nothing here is removed, since nothing says any more whose data they are.
pub async fn forgotten(engine: &Engine, service: Service<'_>) -> Result<Vec<String>> {
    let looking = |fault: Fault| fault.failure("look for what is left of the service");
    let home = &service.store.home;
    let of_it = |name: &str, labels: &BTreeMap<String, String>| {
        home.owned(name, labels, false).filter(|(owner, _)| owner == service.name).map(|(_, object)| object)
    };
    let mut containers = Vec::new();
    for container in engine.containers(&home.label()).await.map_err(looking)? {
        if let Some(object) = of_it(&container.name, &container.labels) {
            // The inner helper is in the network of the service's container.
            containers.push((matches!(object, Object::Service(_)), container.name));
        }
    }
    containers.sort();
    let mut commands: Vec<_> =
        containers.iter().map(|(_, name)| format!("docker rm --force --volumes {}", bare(name))).collect();
    for network in engine.networks(Some(&home.label())).await.map_err(looking)? {
        if of_it(&network.name, &network.labels).is_some() {
            commands.push(format!("docker network rm {}", network.name));
        }
    }
    let name = service.names().name(&Object::Volume);
    if data_labels(engine, service).await?.is_some_and(|labels| is(service, &Object::Volume, &name, &labels, false)) {
        commands.push(format!("docker volume rm {name}"));
    }
    for tag in engine.tags(&service.names().image_repository()).await.map_err(looking)? {
        if service.names().owns_image_tag(&tag) {
            commands.push(format!("docker image rm {tag}, which removes the image as well when it has no other name"));
        }
    }
    Ok(commands)
}
/// Every service container of this service.
pub async fn own(engine: &Engine, service: Service<'_>) -> Result<Vec<(Container, Number)>> {
    let recorded = service.holdings()?.map(|holdings| holdings.containers).unwrap_or_default();
    let is_recorded = |id: &str| recorded.values().any(|made| made.id == id);
    let listed = engine.containers(&service.store.home.label()).await;
    let owned = listed.map_err(|fault| fault.failure("list the containers"))?.into_iter().filter_map(|container| {
        match service.store.home.owned(&container.name, &container.labels, is_recorded(&container.id))? {
            (owner, Object::Service(number)) if owner == service.name => Some((container, number)),
            _ => None,
        }
    });
    Ok(owned.collect())
}
/// The service containers with a number of none in `keep`, and then the tags: the
/// engine refuses to take the last one from an image in use.
async fn discard(engine: &Engine, service: Service<'_>, keep: &[Spec], left: &mut Vec<String>) -> Result<()> {
    let names = service.names();
    let (recorded, built) =
        service.holdings()?.map(|holdings| (holdings.containers, holdings.built_images)).unwrap_or_default();
    for (container, number) in own(engine, service).await? {
        if keep.iter().any(|spec| spec.number == number) {
            continue;
        }
        engine.remove(&container.id).await.map_err(|fault| fault.failure("remove a container"))?;
    }
    for number in recorded.keys().filter(|number| keep.iter().all(|spec| spec.number.to_string() != **number)) {
        forget(engine, service, number, left).await?;
    }
    // Not those of the containers above: one that somebody removed had a tag too.
    let removing = |fault: Fault| fault.failure("remove the tag of an image");
    let mut kept_tags: Vec<_> = keep.iter().filter_map(|spec| names.image_tag(&spec.image_id)).collect();
    for tag in engine.tags(&names.image_repository()).await.map_err(removing)? {
        if !names.owns_image_tag(&tag) || kept_tags.contains(&tag) {
            continue;
        }
        // Anyone can give a tag of this form, and give this one to another image.
        let there = engine.image(&tag).await.map_err(removing)?;
        let is_its = |image: Image| image.is_empty_of_hamn || names.image_tag(&image.id).as_ref() == Some(&tag);
        if !there.is_none_or(is_its) {
            left.push(format!("the tag {tag} stays: Hamn did not give it to the image that has it"));
        } else if drop_tag(engine, &tag, &built, left).await? {
            kept_tags.push(tag);
        }
    }
    let is_kept = |id: &String| names.image_tag(id).is_some_and(|tag| kept_tags.contains(&tag));
    if !built.iter().all(is_kept) {
        service.update_holdings(|holdings| holdings.built_images.retain(is_kept))?;
    }
    Ok(())
}
/// Takes back one tag and the record of its image.
pub async fn untag(engine: &Engine, service: Service<'_>, tag: &str, left: &mut Vec<String>) -> Result<()> {
    let built = service.holdings()?.map(|holdings| holdings.built_images).unwrap_or_default();
    let is_its = |id: &String| service.names().image_tag(id).is_some_and(|its| its == tag);
    if !drop_tag(engine, tag, &built, left).await? && built.iter().any(is_its) {
        service.update_holdings(|holdings| holdings.built_images.retain(|id| !is_its(id)))?;
    }
    Ok(())
}
/// `true`: a container of the user needs the image, whose last name it is, or the
/// user needs an empty one of Hamn, see `Engine::remove_empty`. The record stays
/// with it then, so that a later sweep can take both.
async fn drop_tag(engine: &Engine, tag: &str, built: &BTreeSet<String>, left: &mut Vec<String>) -> Result<bool> {
    match engine.drop_tag(tag, |id| built.contains(id)).await {
        Ok(None) => Ok(false),
        Err(Fault::Refused { status: 409, .. }) => Ok(true),
        Ok(Some(why)) => {
            left.push(format!("the tag {tag} stays, since the image may have no other name: {why}"));
            Ok(false)
        }
        Err(fault) => Err(fault.failure("remove the tag of an image")),
    }
}
/// The record of a container that is gone, and the volumes without a name that
/// it may have left: `docker container prune` does not take them. One that a
/// container of the user has is the user's from now on.
async fn forget(engine: &Engine, service: Service<'_>, number: &str, left: &mut Vec<String>) -> Result<()> {
    let made = service.holdings()?.and_then(|mut holdings| holdings.containers.remove(number));
    let Some(made) = made else { return Ok(()) };
    // The engine's own names; the data volume and those of the user have others.
    let is_nameless = |name: &&String| name.len() == 64 && name.bytes().all(|byte| byte.is_ascii_hexdigit());
    for volume in made.anonymous_volumes.iter().filter(is_nameless) {
        match engine.remove_volume(volume).await {
            Ok(()) | Err(Fault::Missing(_)) => {}
            Err(Fault::Refused { status: 409, .. }) => left.push(format!(
                "the volume {volume} of the removed container is used by another container and stays; when nothing needs it: {} volume rm {volume}",
                engine.by_hand()
            )),
            Err(fault) => return Err(fault.failure("remove a volume of the container")),
        }
    }
    service.update_holdings(|holdings| drop(holdings.containers.remove(number))).map(drop)
}

#[cfg(test)]
#[path = "objects_live.rs"]
mod live;
#[cfg(test)]
#[path = "objects_tests.rs"]
mod tests;
