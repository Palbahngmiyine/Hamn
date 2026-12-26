//! Questions that only a program inside the engine can answer: helpers that
//! print lines and end. Their containers have fixed names, one set for each
//! service: whoever calls holds the lifecycle lock. They are removed in every
//! case, after a drop of the caller in `Engine::making`. Whoever drops one waits
//! for `wake::made` before it gives the lock back or ends its process. What is
//! left all the same, the next `quiet` with `Probes::Remove` removes.
use super::{
    clock,
    engine::{Answer, Attached, Described, Engine, Fault, Network},
    policy::{addresses::Subnet, identity::Object},
    store::{Passed, Service},
};
use crate::model::{Failure, Result};
use bollard::models::{ContainerCreateBody, HostConfig, HostConfigLogConfig};
use futures_util::future::join_all;
use std::{
    collections::HashMap,
    net::{Ipv4Addr, SocketAddrV4},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    net::TcpListener,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// Which kernel the engine runs on: this computer's while `shared_kernel` holds,
/// else asked with `machine` and recorded, where holdings are.
pub async fn kernel(engine: &Engine, service: Service<'_>, helper: &str) -> Result<Kernel> {
    let boot = clock::boot()
        .map_err(|error| Failure::new("operationFailed", format!("cannot tell which boot this is: {error}")))?;
    let known = service.holdings()?.map(|holdings| holdings.shared_kernel);
    if known.as_ref().is_some_and(|shared| shared.as_ref() == Some(&boot)) {
        return Ok(Kernel { boot_id: boot, here: true });
    }
    let boot_id = machine(engine, service, helper).await?.boot_id;
    let shared = (boot_id == boot).then_some(boot);
    let here = shared.is_some();
    if known.is_some_and(|known| known != shared) {
        service.update_holdings(|holdings| holdings.shared_kernel = shared)?;
    }
    Ok(Kernel { boot_id, here })
}
/// The engine of a service, and what has to be known to use it.
pub struct Site {
    pub engine: Engine,
    pub described: Described,
    /// ID of the helper image.
    pub helper: String,
    pub kernel: Kernel,
}
pub struct Kernel {
    pub boot_id: String,
    /// /proc/meminfo of this computer is that of the engine.
    pub here: bool,
}
/// Every route and address of the engine's computer, all tables, from a helper
/// in its network (`hamn-helper routes`). `Err` refuses a new network. As long
/// as `machine`.
pub async fn routes(engine: &Engine, service: Service<'_>, helper: &str) -> Result<Vec<Subnet>> {
    read(engine, service, helper, ("routes", "host"), WITHIN, routes_in).await
}
/// Whether a container reaches a program on 127.0.0.1 of this computer, as with
/// some rootless engines; for the answer of a registration only. `false` also
/// where no address is known that could lead there, as with Docker Desktop. An
/// error when nothing came and there were more addresses than are tried. Up to
/// 25 s, and what the engine takes to make and to remove the helpers.
pub async fn reaches_loopback(site: &Site, service: Service<'_>) -> Result<bool> {
    let doing = "find out whether containers reach 127.0.0.1 of this computer";
    let engine = &site.engine;
    let routes = routes(engine, service, &site.helper).await?;
    let networks = if site.described.info.rootless {
        Some(engine.networks(None).await.map_err(|fault| fault.failure(doing))?)
    } else {
        None
    };
    let ranges = |networks: Vec<Network>| -> Vec<_> {
        networks.iter().flat_map(|network| &network.subnets).filter_map(|subnet| Subnet::parse(subnet)).collect()
    };
    let gateways = gateways(&routes, networks.map(ranges).as_deref());
    if gateways.is_empty() {
        return Ok(false);
    }
    let failed = |error| Failure::new("operationFailed", format!("cannot {doing}: {error}"));
    let here = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.map_err(failed)?;
    let port = here.local_addr().map_err(failed)?.port();
    // At once, so each has a name of its own. Nothing else has these now.
    let names = [Object::ProbeSender, Object::ProbeReceiver, Object::ProbeReader];
    let senders: Vec<_> = gateways
        .iter()
        .zip(&names)
        .map(|(gateway, name)| {
            Helper::new(service, &site.helper, name, DEFAULT_BRIDGE).send(SocketAddrV4::new(*gateway, port))
        })
        .collect();
    let said = carried(engine, |engine, unwanted| async move {
        Ok(join_all(senders.iter().map(|sender| run(&engine, sender, SEND + WITHIN, &unwanted))).await)
    });
    let said = said.await.map_err(|fault| fault.failure(doing))?;
    // Something else can listen at that address: only a connection that came
    // here is one.
    let connected = |said: &Said| said.code == 0 && reached_in(&said.output) == Some(true);
    if said.iter().any(|said| matches!(said, Ok(Some(said)) if connected(said)))
        && let Ok(accepted) = tokio::time::timeout(Duration::from_secs(1), here.accept()).await
    {
        return accepted.map(|_| true).map_err(failed);
    }
    said.into_iter().collect::<Answer<Vec<_>>>().map_err(|fault| fault.failure(doing))?;
    if gateways.len() > names.len() {
        let reason = format!("its engine is in {} networks, and only {} were tried", gateways.len(), names.len());
        return Err(Failure::new("operationFailed", format!("cannot {doing}: {reason}")));
    }
    Ok(false)
}
/// Where the loopback of this computer can be for a container, the most likely
/// first. `networks`: those of an engine that says that it is rootless. It is in
/// a network of RootlessKit then, which is whatever its user chose (`--cidr`):
/// one of the routes that is no network of the engine itself.
fn gateways(routes: &[Subnet], networks: Option<&[Subnet]>) -> Vec<Ipv4Addr> {
    let usual = routes.iter().filter(|route| route.to_string() == ROOTLESS);
    let others = networks.into_iter().flat_map(|networks| routes.iter().filter(|route| !networks.contains(route)));
    let mut gateways = Vec::new();
    for gateway in usual.chain(others).filter_map(|route| route.second()) {
        if !gateway.is_loopback() && !gateways.contains(&gateway) {
            gateways.push(gateway);
        }
    }
    gateways
}
pub struct Machine {
    pub boot_id: String,
    pub available_bytes: u64,
}
/// Within 10 s, and what the engine takes to make and to remove the helper.
pub async fn machine(engine: &Engine, service: Service<'_>, helper: &str) -> Result<Machine> {
    read(engine, service, helper, ("machine", "none"), WITHIN, machine_in).await
}
/// What `Passed` would have to say now, without a helper. `isolationUnknown`
/// for an engine without a default bridge, from which alone it can be tried.
pub async fn conditions(engine: &Engine, described: &Described, network: &Network, boot_id: &str) -> Result<Passed> {
    let default_bridge_id = default_bridge(engine).await?.ok_or_else(|| {
        Failure::new(
            "isolationUnknown",
            "cannot tell whether the Docker Engine keeps networks apart, because it has no default bridge network to try it from; its configuration may have \"bridge\": \"none\"",
        )
    })?;
    Ok(Passed {
        network_id: network.id.clone(),
        default_bridge_id,
        engine_version: described.version.version.clone(),
        firewall: described.info.firewall.clone(),
        boot_id: boot_id.into(),
    })
}
/// For the moment before a service starts: `isolationUnknown` when the engine
/// was started again since `passed`, perhaps with another configuration. Asks no
/// helper.
pub async fn still(engine: &Engine, passed: &Passed) -> Result<()> {
    if default_bridge(engine).await?.as_ref() == Some(&passed.default_bridge_id) {
        return Ok(());
    }
    Err(Failure::new(
        "isolationUnknown",
        "the Docker Engine was started again since it was seen to keep networks apart, so that has to be tried again",
    ))
}
/// Its ID, which is another one after each start of the engine.
async fn default_bridge(engine: &Engine) -> Result<Option<String>> {
    let found = engine.network(DEFAULT_BRIDGE).await;
    Ok(found.map_err(|fault| fault.failure("find the default bridge network"))?.map(|bridge| bridge.id))
}
/// Whether another bridge is kept out of `network`: `Ok(())` only when a
/// connection from the default bridge was seen to get no answer while its
/// receiver ran in `network`. `isolationMissing` when the connection came;
/// `notFound` when something has gone that can be made again; `isolationUnknown`
/// for everything else. Up to 25 s, and what the engine takes to make and to
/// remove the two helpers.
///
/// Not from a bridge of its own: rules that an earlier configuration of the
/// engine left in the kernel can stop that one and let services through to each
/// other (design 17.4).
pub async fn isolation(engine: &Engine, service: Service<'_>, helper: &str, network: &Network) -> Result<()> {
    let receiver = Helper::new(service, helper, &Object::ProbeReceiver, &network.id)
        .command(vec!["receive".into(), RECEIVER_PORT.to_string()]);
    let sender = Helper::new(service, helper, &Object::ProbeSender, DEFAULT_BRIDGE);
    let network = network.id.clone();
    let tried = carried(engine, |engine, unwanted| async move {
        let receiver = create(&engine, &receiver, &unwanted).await?;
        let reached = reaches(&engine, &receiver, sender, &network, &unwanted).await;
        let removed = engine.remove(&receiver).await;
        let reached = reached?;
        if !reached {
            removed?;
        }
        Ok(reached)
    });
    let trying = "tell whether the Docker Engine keeps networks apart";
    match tried.await {
        Ok(false) => Ok(()),
        Ok(true) => Err(Failure::new(
            "isolationMissing",
            format!(
                "the Docker Engine does not keep networks apart: a container on its default bridge reached the network of service {}, and other services could as well; its configuration may have \"iptables\": false or the gateway mode nat-unprotected",
                service.name
            ),
        )),
        Err(fault @ Fault::Missing(_)) => Err(fault.failure(trying)),
        Err(fault) => Err(Failure { code: "isolationUnknown".into(), ..fault.failure(trying) }),
    }
}
/// Whether `sender` gets through to `receiver`, which was made in `network`. An
/// error unless both were able to connect, and the receiver still is.
async fn reaches(
    engine: &Engine,
    receiver: &str,
    sender: Helper,
    network: &str,
    unwanted: &CancellationToken,
) -> Answer<bool> {
    let silent = |which: &str| Fault::Unanswered(format!("the {which} connection helper did not answer in time"));
    // The attachment is held to the end: the receiver ends with its input.
    let (address, _input) =
        wanted(WITHIN, unwanted, receives(engine, receiver)).await.unwrap_or_else(|| Err(silent("receiving")))?;
    let said = run(engine, &sender.send(address), SEND + WITHIN, unwanted).await?.ok_or_else(|| silent("sending"))?;
    let reached = reached_in(&said.output).filter(|_| said.code == 0).ok_or_else(|| {
        Fault::Broken(format!("the sending connection helper found something else: {}", said.errors.trim_end()))
    })?;
    if reached {
        return Ok(true);
    }
    // Nothing answers either at the address of one that has ended or that was
    // taken off its network.
    let there = engine.container(receiver).await?;
    if there.is_some_and(|there| there.running && there.networks.values().any(|(id, _)| id == network)) {
        return Ok(false);
    }
    Err(Fault::Unanswered("the receiving connection helper did not stay in its network".into()))
}
/// Starts it, and gives the address where it receives.
async fn receives(engine: &Engine, id: &str) -> Answer<(SocketAddrV4, Attached)> {
    let mut attached = engine.attach(id, true).await?;
    engine.start(id).await?;
    let mut line = Vec::new();
    let read = BufReader::new((&mut attached.output).take(LINE_MAX)).read_until(b'\n', &mut line).await;
    read.map_err(|error| Fault::Unanswered(format!("the output of the receiving connection helper: {error}")))?;
    match ready_in(&line).filter(|address| address.port() == RECEIVER_PORT) {
        Some(address) => Ok((address, attached)),
        None => {
            let errors = attached.errors.borrow().trim_end().to_owned();
            Err(Fault::Broken(format!("the receiving connection helper is not ready: {errors}")))
        }
    }
}

/// More than any role that answers once writes (guest/helper/PROTOCOL.md, 8).
const ANSWER_MAX: usize = 128 << 10;
/// More than `ready` and an address.
const LINE_MAX: u64 = 64;
const WITHIN: Duration = Duration::from_secs(10);
const DEFAULT_BRIDGE: &str = "bridge";
/// Any: the receiver is alone in its container.
const RECEIVER_PORT: u16 = 9000;
/// How long the sender waits. A next hop that does not answer is told after
/// about 3 s, and is no block.
const SEND: Duration = Duration::from_millis(4500);
/// The network of the computer that RootlessKit gives to a rootless engine unless
/// it is told another one. The gateway in it, `Subnet::second`, can stand for the
/// loopback of the real one.
/// https://github.com/rootless-containers/rootlesskit/blob/master/pkg/network/pasta/pasta.go
const ROOTLESS: &str = "10.0.2.0/24";

/// Runs a role in a network and gives what `parse` finds in its whole answer.
/// `within` begins with the container.
async fn read<T>(
    engine: &Engine,
    service: Service<'_>,
    helper: &str,
    (role, network): (&str, &str),
    within: Duration,
    parse: impl FnOnce(&[u8]) -> Option<T>,
) -> Result<T> {
    let doing = format!("ask the connection helper for {role}");
    let failed = |reason: String| Failure::new("operationFailed", format!("cannot {doing}: {reason}"));
    let helper = Helper::new(service, helper, &Object::ProbeReader, network).command(vec![role.into()]);
    let said = carried(engine, move |engine, unwanted| async move { run(&engine, &helper, within, &unwanted).await });
    let said = said
        .await
        .map_err(|fault| fault.failure(&doing))?
        .ok_or_else(|| failed(format!("no answer in {within:?}")))?;
    if said.code != 0 {
        return Err(failed(format!("it ended with {}: {}", said.code, said.errors.trim_end())));
    }
    parse(&said.output).ok_or_else(|| Failure::new("invalidResponse", format!("cannot {doing}: its answer is not one")))
}
/// Does `work` in `Engine::making`, to its end also when the caller is dropped,
/// which its token tells it. The engine makes a container that nobody waits for
/// all the same, and until then nobody finds one to remove.
async fn carried<T: Send + 'static, F: Future<Output = Answer<T>> + Send + 'static>(
    engine: &Engine,
    work: impl FnOnce(Engine, CancellationToken) -> F,
) -> Answer<T> {
    let unwanted = CancellationToken::new();
    let _caller = unwanted.clone().drop_guard();
    let done = engine.making.spawn(work(engine.clone(), unwanted)).await;
    done.unwrap_or_else(|error| Err(Fault::Unknown(error.to_string())))
}
/// `None` after `within`, and as soon as nobody waits any more.
async fn wanted<T>(within: Duration, unwanted: &CancellationToken, answer: impl Future<Output = T>) -> Option<T> {
    unwanted.run_until_cancelled(tokio::time::timeout(within, answer)).await?.ok()
}

/// A container with the helper, to be made. Nothing but a program that prints
/// and connects (requirement 13.12).
struct Helper {
    name: String,
    body: ContainerCreateBody,
}
impl Helper {
    fn new(service: Service<'_>, image: &str, object: &Object, network: &str) -> Self {
        let labels = service.names().labels(object);
        let body = ContainerCreateBody {
            image: Some(image.into()),
            labels: Some(labels.into_iter().map(|(name, value)| (name.to_owned(), value)).collect()),
            // With an input, what it prints and why it fails are apart.
            open_stdin: Some(true),
            stdin_once: Some(true),
            host_config: Some(HostConfig {
                network_mode: Some(network.into()),
                // An engine that maps the users of its containers to others gives
                // its own network only to one that is not mapped. The image runs
                // as nobody all the same.
                userns_mode: (network == "host").then(|| "host".into()),
                cap_drop: Some(vec!["ALL".into()]),
                security_opt: Some(vec!["no-new-privileges".into()]),
                readonly_rootfs: Some(true),
                pids_limit: Some(16),
                log_config: Some(HostConfigLogConfig { typ: Some("none".into()), config: None }),
                ..HostConfig::default()
            }),
            ..ContainerCreateBody::default()
        };
        Self { name: service.names().name(object), body }
    }
    fn command(mut self, command: Vec<String>) -> Self {
        self.body.cmd = Some(command);
        self
    }
    fn send(self, to: SocketAddrV4) -> Self {
        self.command(vec!["send".into(), to.to_string(), SEND.as_millis().to_string()])
    }
    /// Only a container with its labels: anyone can take the name.
    async fn remove(&self, engine: &Engine) -> Answer<()> {
        let ours: &HashMap<_, _> = self.body.labels.as_ref().expect("`new` gives it labels");
        match engine.container(&self.name).await? {
            None => Ok(()),
            Some(there) if ours.iter().all(|(label, value)| there.labels.get(label) == Some(value)) => {
                engine.remove(&there.id).await
            }
            Some(_) => Err(Fault::Broken(format!("container {} is not one of Hamn's", self.name))),
        }
    }
}
/// What a helper left that has ended.
struct Said {
    code: i64,
    output: Vec<u8>,
    errors: String,
}
/// From its creation to its removal. `Ok(None)`: no answer `within` that time.
async fn run(
    engine: &Engine,
    helper: &Helper,
    within: Duration,
    unwanted: &CancellationToken,
) -> Answer<Option<Said>> {
    let id = create(engine, helper, unwanted).await?;
    let said = wanted(within, unwanted, said(engine, &id)).await.transpose();
    let removed = engine.remove(&id).await;
    let said = said?;
    removed.map(|()| said)
}
/// A process that was killed can have left a container of this name, or the
/// engine still makes one for it: that has taken the name already, and nothing
/// can be found to remove before it is there.
async fn create(engine: &Engine, helper: &Helper, unwanted: &CancellationToken) -> Answer<String> {
    let begun = Instant::now();
    loop {
        match engine.create(&helper.name, helper.body.clone()).await {
            Ok((id, _)) => return Ok(id),
            Err(Fault::Refused { status: 409, .. }) if begun.elapsed() < WITHIN && !unwanted.is_cancelled() => {
                helper.remove(engine).await?;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            // It can be there all the same. When nobody waits any more, the name
            // can be that of the next caller's already.
            Err(fault @ Fault::Unknown(_)) if !unwanted.is_cancelled() => {
                let _ = helper.remove(engine).await;
                return Err(fault);
            }
            Err(fault) => return Err(fault),
        }
    }
}

/// Starts it and reads until it has ended.
async fn said(engine: &Engine, id: &str) -> Answer<Said> {
    let Attached { output, errors, input: _open } = engine.attach(id, true).await?;
    engine.start(id).await?;
    let mut said = Vec::new();
    let read = output.take(ANSWER_MAX as u64 + 1).read_to_end(&mut said).await;
    read.map_err(|error| Fault::Unanswered(format!("the output of the connection helper: {error}")))?;
    if said.len() > ANSWER_MAX {
        return Err(Fault::Broken("the connection helper does not stop writing".into()));
    }
    engine.wait(id).await?;
    let ended = engine.container(id).await?;
    let ended = ended.ok_or_else(|| Fault::Missing("someone removed the connection helper".into()))?;
    let errors = errors.borrow().clone();
    Ok(Said { code: ended.exit_code, output: said, errors })
}

/// Both lines, in order, and nothing else.
fn machine_in(said: &[u8]) -> Option<Machine> {
    let (boot_id, rest) = str::from_utf8(said).ok()?.strip_prefix("boot_id ")?.split_once('\n')?;
    let kib = rest.strip_prefix("mem_available_kib ")?.strip_suffix('\n')?;
    let digits = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    let is_uuid = boot_id.split('-').map(str::len).eq([8, 4, 4, 4, 12]) && boot_id.split('-').all(digits);
    if !is_uuid || !kib.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(Machine { boot_id: boot_id.into(), available_bytes: kib.parse::<u64>().ok()?.checked_mul(1024)? })
}

/// Whole only with `end` as the last line: a range that is missing would be
/// taken for a free one. The helper has none without a route.
fn routes_in(said: &[u8]) -> Option<Vec<Subnet>> {
    let lines = str::from_utf8(said).ok()?.strip_suffix("\nend\n")?;
    lines.split('\n').map(|line| Subnet::parse(line.strip_prefix("route ")?)).collect()
}

/// The whole line by which a helper says that it can connect and receive.
fn ready_in(line: &[u8]) -> Option<SocketAddrV4> {
    str::from_utf8(line).ok()?.strip_prefix("ready ")?.strip_suffix('\n')?.parse().ok()
}
/// Whether the sender, which was ready, got through. `None` for anything but
/// its two lines: a refusal is an answer too, and tells of no block.
fn reached_in(said: &[u8]) -> Option<bool> {
    let end = said.iter().position(|byte| *byte == b'\n')? + 1;
    ready_in(&said[..end])?;
    match &said[end..] {
        b"result connected\n" => Some(true),
        b"result timeout\n" => Some(false),
        _ => None,
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "probe_live.rs"]
mod live;
#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
