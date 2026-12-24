//! Questions that only a program inside the engine can answer: one helper that
//! prints lines and ends. Its containers have fixed names, one set for each
//! service: whoever calls holds the lifecycle lock. Removes them in every case;
//! after a drop the next `quiet` with `Probes::Remove` does.
use super::{
    clock,
    engine::{Answer, Attached, Described, Engine, Fault, Network},
    policy::{addresses::Subnet, identity::Object},
    store::{Passed, Service},
};
use crate::model::{Failure, Result};
use bollard::models::{ContainerCreateBody, HostConfig, HostConfigLogConfig};
use std::{collections::HashMap, time::Duration};
use tokio::{io::AsyncReadExt, time::Instant};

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
/// Whether a container reaches a program on 127.0.0.1 of this computer (old
/// rootless engines); for the answer of a registration only.
pub async fn reaches_loopback(_engine: &Engine, _service: Service<'_>, _helper: &str) -> Result<bool> {
    todo!()
}
pub struct Machine {
    pub boot_id: String,
    pub available_bytes: u64,
}
/// Within 10 s, and what the engine takes to make and to remove the helper.
pub async fn machine(engine: &Engine, service: Service<'_>, helper: &str) -> Result<Machine> {
    read(engine, service, helper, ("machine", "none"), WITHIN, machine_in).await
}
/// What `Passed` would have to say now, without a helper.
pub async fn conditions(
    _engine: &Engine,
    _described: &Described,
    _network: &Network,
    _boot_id: &str,
) -> Result<Passed> {
    todo!()
}
/// Whether another bridge is kept out of `network`: `Ok(())` only for a seen
/// timeout with a living receiver. `isolationMissing` when the connection
/// came, `isolationUnknown` for everything else. Within 30 s.
pub async fn isolation(_engine: &Engine, _service: Service<'_>, _helper: &str, _network: &Network) -> Result<()> {
    todo!()
}

/// More than any role that answers once writes (guest/helper/PROTOCOL.md, 8).
const ANSWER_MAX: usize = 128 << 10;
const WITHIN: Duration = Duration::from_secs(10);

/// Runs a role in a network and gives what `parse` finds in its whole answer.
/// `within` begins with the container: the engine goes on with a creation that
/// nobody waits for, and the removal would come before the container.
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
    let name = service.names().name(&Object::ProbeReader);
    let body = body(service, helper, role, network);
    let answer = match create(engine, &name, &body).await {
        Ok(id) => tokio::time::timeout(within, answer(engine, &id)).await,
        Err(fault) => Ok(Err(fault)),
    };
    let removed = remove(engine, &name, &body).await;
    let (code, said, errors) =
        answer.map_err(|_| failed(format!("no answer in {within:?}")))?.map_err(|fault| fault.failure(&doing))?;
    removed.map_err(|fault| fault.failure("remove a connection helper"))?;
    if code != 0 {
        return Err(failed(format!("it ended with {code}: {}", errors.trim_end())));
    }
    parse(&said).ok_or_else(|| Failure::new("invalidResponse", format!("cannot {doing}: its answer is not one")))
}

/// Nothing but a program that reads and prints (requirement 13.12).
fn body(service: Service<'_>, helper: &str, role: &str, network: &str) -> ContainerCreateBody {
    let labels = service.names().labels(&Object::ProbeReader);
    ContainerCreateBody {
        image: Some(helper.into()),
        cmd: Some(vec![role.into()]),
        labels: Some(labels.into_iter().map(|(name, value)| (name.to_owned(), value)).collect()),
        // With an input, what it prints and why it fails are apart.
        open_stdin: Some(true),
        stdin_once: Some(true),
        host_config: Some(HostConfig {
            network_mode: Some(network.into()),
            // An engine that maps the users of its containers to others gives its
            // own network only to one that is not mapped. The image runs as
            // nobody all the same.
            userns_mode: (network == "host").then(|| "host".into()),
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

/// A call that was dropped can have left a container of this name, or the engine
/// still makes one for it: that has taken the name already, and nothing can be
/// found to remove before it is there.
async fn create(engine: &Engine, name: &str, body: &ContainerCreateBody) -> Answer<String> {
    let begun = Instant::now();
    loop {
        match engine.create(name, body.clone()).await {
            Err(Fault::Refused { status: 409, .. }) if begun.elapsed() < WITHIN => {
                remove(engine, name, body).await?;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            made => return made.map(|(id, _)| id),
        }
    }
}

/// The exit status, standard output and standard error of a new container.
async fn answer(engine: &Engine, id: &str) -> Answer<(i64, Vec<u8>, String)> {
    let Attached { output, errors, input: _open } = engine.attach(id, true).await?;
    engine.start(id).await?;
    let mut said = Vec::new();
    let read = output.take(ANSWER_MAX as u64 + 1).read_to_end(&mut said).await;
    read.map_err(|error| Fault::Unknown(format!("the output of the connection helper: {error}")))?;
    if said.len() > ANSWER_MAX {
        return Err(Fault::Broken("the connection helper does not stop writing".into()));
    }
    engine.wait(id).await?;
    let ended = engine.container(id).await?;
    let ended = ended.ok_or_else(|| Fault::Missing("someone removed the connection helper".into()))?;
    let errors = errors.borrow().clone();
    Ok((ended.exit_code, said, errors))
}

/// Only a container with the labels of `body`: anyone can take the name.
async fn remove(engine: &Engine, name: &str, body: &ContainerCreateBody) -> Answer<()> {
    let ours: &HashMap<_, _> = body.labels.as_ref().expect("`body` has labels");
    match engine.container(name).await? {
        None => Ok(()),
        Some(there) if ours.iter().all(|(label, value)| there.labels.get(label) == Some(value)) => {
            engine.remove(&there.id).await
        }
        Some(_) => Err(Fault::Broken(format!("container {name} is not one of Hamn's"))),
    }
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

#[cfg(test)]
#[path = "probe_tests.rs"]
mod tests;
