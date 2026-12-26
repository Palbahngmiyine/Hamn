//! Whether the memory is there: what is measured, under which lock, and the
//! record that promises it. The decision itself is `policy::Limits`, and
//! `policy::accounting` has what counts. A refusal is the object of macOS.
//!
//! Every engine that a service of this home is recorded in is asked, since
//! those on one kernel share its memory. The engine of the service itself has
//! to answer. Another one has `OTHER` for it, because a wake holds the lock
//! meanwhile; without an answer its services count as their on-records say. One
//! that is off and that a question would start is not asked.
use super::{
    clock,
    engine::{Answer, Described, Engine, Engines},
    policy::{
        self, Snapshot,
        accounting::{self, Computer, Kernel, Measured, Other, Running, measure},
        identity::Object,
        limits,
        system::System,
    },
    probe::{self, Site},
    spec::Spec,
    store::{Holdings, LockName, On, Place, Record, Service, Store},
    wake::not_valid,
    wsl::Windows,
};
use crate::{
    model::{Failure, Result},
    private_files::Lock,
};
use futures_util::future::{join_all, try_join_all};
use serde_json::{Value, json};
use std::{collections::BTreeMap, ffi::CString, time::Duration};
use tokio_util::sync::CancellationToken;

/// How long an engine has that nobody needs for this start.
const OTHER: Duration = Duration::from_secs(2);

/// Whether a service may start, and else the refusal.
pub type Verdict = std::result::Result<Memory, Value>;
/// What it was judged by, as in a refusal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Memory {
    pub total_mib: Option<u64>,
    pub running_mib: Option<u64>,
}

/// The lock is held until this is dropped: when the engine says that the
/// container runs, or the start has failed. Dropped before `keep`, it also
/// removes the on-record: nothing was started.
pub struct Promise {
    _lock: Lock,
    record: std::path::PathBuf,
    kept: bool,
}
impl Promise {
    pub fn keep(&mut self) {
        self.kept = true
    }
}
impl Drop for Promise {
    fn drop(&mut self) {
        if !self.kept {
            let _ = crate::private_files::remove(&self.record);
        }
    }
}
/// Takes the admission lock (60 s), then measures: the engine of `site`, the
/// other recorded ones through `engines`, the kernels under them. An engine of
/// its own that does not answer, or a value that cannot be read, is an `Err`;
/// so is a damaged on-record of a service that this engine does not have.
/// The limits are those of service-admission.json. Writes the on-record before
/// it returns `Ok(Ok(_))`. Lifecycle lock held.
pub async fn promise(
    engines: &Engines,
    service: Service<'_>,
    site: &Site,
    spec: &Spec,
) -> Result<std::result::Result<Promise, Value>> {
    let limits = recorded(service)?.limits;
    let lock = one_at_a_time(service.store).await?;
    if let Err(refusal) = judge(engines, service, site, spec, &limits).await? {
        return Ok(Err(refusal));
    }
    let on = On {
        schema_version: 1,
        place: service.holdings()?.ok_or_else(|| service.no_holdings())?.place,
        engine_id: site.described.id.clone(),
        memory_mib: spec.wanted.memory_mib,
        boot_id: site.kernel.boot_id.clone(),
        host_boot: boot()?,
    };
    service.write(Record::On, &on)?;
    Ok(Ok(Promise { _lock: lock, record: service.dir().join("service-on.json"), kept: false }))
}
/// The same question before a replacement: `spec` with `limits`, while what
/// the service has now counts as gone (requirement 12.21). Promises nothing.
/// Lifecycle lock not held: it is taken here (60 s) where a helper has to read
/// the memory, whose name is that of a helper of a wake.
pub async fn look(
    engines: &Engines,
    service: Service<'_>,
    site: &Site,
    spec: &Spec,
    limits: &policy::Limits,
) -> Result<Verdict> {
    let _alone = if site.kernel.here {
        None
    } else {
        let lifecycle = LockName::Lifecycle(service.name.to_owned());
        Some(service.store.lock(lifecycle, Duration::from_secs(60), &CancellationToken::new()).await?)
    };
    look_alone(engines, service, site, spec, limits).await
}
/// `look` for a caller that holds the lifecycle lock.
pub async fn look_alone(
    engines: &Engines,
    service: Service<'_>,
    site: &Site,
    spec: &Spec,
    limits: &policy::Limits,
) -> Result<Verdict> {
    let _one = one_at_a_time(service.store).await?;
    judge(engines, service, site, spec, limits).await
}
/// The same before a first registration, as far as nothing has to be made for it:
/// `None` when only a container could tell what memory `engine` has. Early, and
/// only that: a build can take minutes, and `look_alone` asks again after it.
pub async fn look_before(
    engines: &Engines,
    service: Service<'_>,
    (engine, described): (&Engine, &Described),
    spec: &Spec,
    limits: &policy::Limits,
) -> Result<Option<Verdict>> {
    let known = Known::read(service.store)?;
    let which = &Which::new(&described.id, engine.place.as_ref());
    let mut there = known.services.iter().filter_map(|other| other.holdings.as_ref());
    if !there.any(|there| Which::of(there) == *which && there.shared_kernel.as_ref() == Some(&known.boot)) {
        return Ok(None);
    }
    let _one = one_at_a_time(service.store).await?;
    let (own, others) =
        tokio::join!(running(engine, service.store, &known), ask(engines, service.store, &known, Some(which)));
    let (own, _) = own.map_err(|fault| fault.failure("measure the memory of the running services"))?;
    let Some(available_bytes) = available() else { return Ok(None) };
    let total_bytes = described.total_memory_bytes;
    let ground = Ground { which, boot_id: &known.boot, total_bytes, available_bytes, windows_bytes: None, running: &own };
    weigh(service, spec, limits, &known, &ground, &others).map(Some)
}
/// Whether Windows has the memory of `spec`, before a distribution is started for
/// it or an image is made (requirement 15.12). Early, and only that: two
/// services that wake at once can both pass, and `promise` sees both.
/// `replaced_used_bytes`: what the running container uses that this start
/// replaces, else `Some(0)`. Linux: always `Ok(Ok(()))`.
pub fn first_look(
    windows: &Windows,
    service: Service<'_>,
    spec: &Spec,
    replaced_used_bytes: Option<u64>,
) -> Result<std::result::Result<(), Value>> {
    if service.store.system != System::Windows {
        return Ok(Ok(()));
    }
    let pressure =
        accounting::windows_first_look(windows.available_bytes(), replaced_used_bytes, spec.wanted.memory_mib);
    let reason = match pressure {
        Some(accounting::Pressure::Normal) => return Ok(Ok(())),
        Some(accounting::Pressure::Critical) => "memoryPressure",
        None => "measurementFailed",
    };
    let measured =
        Measured { total_mib: None, running_mib: None, pressure, left_mib: None, windows_left_mib: None };
    let known = Known::read(service.store)?;
    let others = known.services.iter().filter(|other| other.name != service.name);
    let on = others.filter_map(|other| Some((&other.name, other.on.as_ref().ok()?.as_ref()?)));
    let rows: Vec<_> = on
        .map(|(name, on)| Row { name: name.clone(), memory_mib: Some(on.memory_mib.into()), verified: false })
        .collect();
    Ok(Err(refusal(service.name, spec, &recorded(service)?.limits, &measured, vec![reason], &rows)))
}
async fn one_at_a_time(store: &Store) -> Result<Lock> {
    store.lock(LockName::Admission, Duration::from_secs(60), &CancellationToken::new()).await
}
fn boot() -> Result<String> {
    clock::boot().map_err(|error| Failure::new("operationFailed", format!("cannot tell the boot: {error}")))
}
/// Admission lock held.
async fn judge(
    engines: &Engines,
    service: Service<'_>,
    site: &Site,
    spec: &Spec,
    limits: &policy::Limits,
) -> Result<Verdict> {
    let known = Known::read(service.store)?;
    let which = &Which::new(&site.described.id, site.engine.place.as_ref());
    let (own, others) =
        tokio::join!(running(&site.engine, service.store, &known), ask(engines, service.store, &known, Some(which)));
    let (own, _) = own.map_err(|fault| fault.failure("measure the memory of the running services"))?;
    // After what the services use: what one of them takes meanwhile is counted
    // twice then, and in the other order not at all.
    let available_bytes = if site.kernel.here {
        available().ok_or_else(|| Failure::new("operationFailed", "cannot read the available memory of this computer"))?
    } else {
        probe::machine(&site.engine, service, &site.helper).await?.available_bytes
    };
    let ground = Ground {
        which,
        boot_id: &site.kernel.boot_id,
        total_bytes: site.described.total_memory_bytes,
        available_bytes,
        windows_bytes: engines.windows.available_bytes(),
        running: &own,
    };
    weigh(service, spec, limits, &known, &ground, &others)
}
/// `MemAvailable` of this computer.
fn available() -> Option<u64> {
    accounting::available_bytes(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

/// One engine. Its ID alone does not tell: an imported copy of a distribution has
/// that of the first, and both can run, with containers of the same IDs.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Which {
    engine_id: String,
    /// As WSL compares names. `None`: no distribution.
    distribution: Option<String>,
}
impl Which {
    fn new(engine_id: &str, place: Option<&Place>) -> Self {
        let distribution = match place {
            Some(Place::Wsl { distribution, .. }) => Some(distribution.to_ascii_lowercase()),
            _ => None,
        };
        Self { engine_id: engine_id.to_owned(), distribution }
    }
    fn of(holdings: &Holdings) -> Self {
        Self::new(&holdings.engine_id, Some(&holdings.place))
    }
    fn on(on: &On) -> Self {
        Self::new(&on.engine_id, Some(&on.place))
    }
}

/// What is recorded of the services of this home.
struct Known {
    /// Of this computer, now.
    boot: String,
    services: Vec<Recorded>,
}
struct Recorded {
    name: String,
    /// `None`: none, or not readable. What runs is found by its labels then,
    /// and counts as nobody's that a start would replace.
    holdings: Option<Holdings>,
    /// Without one from before this computer started.
    on: Result<Option<On>>,
}
impl Known {
    fn read(store: &Store) -> Result<Self> {
        let boot = boot()?;
        let mut services = Vec::new();
        for name in store.services()? {
            let service = store.service(&name)?;
            let on = service.read::<On>(Record::On);
            let on = on.map(|on| on.filter(|on| clock::same_boot(&on.host_boot, &boot)));
            services.push(Recorded { holdings: service.recorded().ok().flatten(), on, name });
        }
        Ok(Self { boot, services })
    }
    fn on(&self) -> impl Iterator<Item = &On> {
        self.services.iter().filter_map(|service| service.on.as_ref().ok()?.as_ref())
    }
    /// The recorded engines, and the places that lead to each.
    fn engines(&self) -> BTreeMap<Which, Vec<&Place>> {
        let mut engines = BTreeMap::<_, Vec<_>>::new();
        let holdings = self.services.iter().filter_map(|service| service.holdings.as_ref());
        let holdings = holdings.map(|holdings| (Which::of(holdings), &holdings.place));
        for (which, place) in holdings.chain(self.on().map(|on| (Which::on(on), &on.place))) {
            let places = engines.entry(which).or_default();
            if !places.contains(&place) {
                places.push(place);
            }
        }
        engines
    }
    /// The kernel of another engine, as its services were switched on. A helper
    /// there could be left behind, where nothing looks for it. An engine of
    /// which this is not known shares the memory of `own`, which can only refuse.
    fn kernel<'a>(&'a self, which: &Which, own: &'a str) -> &'a str {
        let mut holdings = self.services.iter().filter_map(|service| service.holdings.as_ref());
        if holdings.any(|holdings| Which::of(holdings) == *which && holdings.shared_kernel.is_some()) {
            return &self.boot;
        }
        let kernels = || self.on().filter(|on| Which::on(on) == *which).map(|on| on.boot_id.as_str());
        kernels().find(|kernel| *kernel == own).or(kernels().next()).unwrap_or(own)
    }
}

/// A running service container, see `accounting::Running`.
struct Runs {
    /// With the name of the distribution before it: see `Which`.
    id: String,
    service: String,
    owned: bool,
    limit_bytes: u64,
    used_bytes: Option<u64>,
}
impl Runs {
    fn counted(&self) -> Running<'_> {
        Running {
            id: &self.id,
            service: &self.service,
            owned: self.owned,
            limit_bytes: self.limit_bytes,
            used_bytes: self.used_bytes,
        }
    }
}
/// The service containers of this home that run in `engine`, and the names of
/// all containers there that run for each of its services, but for those that
/// look something up and end.
async fn running(engine: &Engine, store: &Store, known: &Known) -> Answer<(Vec<Runs>, Names)> {
    let within = Which::new("", engine.place.as_ref()).distribution.unwrap_or_default();
    let recorded = |id: &String| {
        let mut holdings = known.services.iter().filter_map(|service| service.holdings.as_ref());
        holdings.any(|holdings| holdings.containers.values().any(|made| made.id == *id))
    };
    let listed = engine.containers(&store.home.label()).await?;
    let counted = listed.iter().filter(|container| container.running).filter_map(|container| {
        Some((container, store.home.counted(&container.name, &container.labels, recorded(&container.id))?))
    });
    let within = &within;
    let running = counted.map(|(container, what)| async move {
        let used_bytes = engine.used_bytes(&container.id).await?;
        // A service that went to sleep since the list has no memory to read,
        // and none is promised to it.
        if used_bytes.is_none() && !engine.container(&container.id).await?.is_some_and(|now| now.running) {
            return Ok(None);
        }
        Ok(Some(Runs {
            id: format!("{within}/{}", container.id),
            service: what.service,
            owned: what.owned,
            limit_bytes: container.limits.memory.max(0) as u64,
            used_bytes,
        }))
    });
    let running = try_join_all(running).await?.into_iter().flatten().collect();
    let mut names = Names::new();
    for container in listed.iter().filter(|container| container.running) {
        if let Some((service, Object::Service(_) | Object::InnerHelper | Object::OuterHelper)) =
            store.home.owned(&container.name, &container.labels, recorded(&container.id))
        {
            names.entry(service).or_default().push(container.name.trim_start_matches('/').to_owned());
        }
    }
    Ok((running, names))
}
type Names = BTreeMap<String, Vec<String>>;

/// What an engine says that has only to be looked at.
enum Look {
    Answers { total_bytes: u64, running: Vec<Runs>, names: Names },
    /// Not reached, not in time, not to the end, or another engine is there.
    Silent,
    /// Nothing can run there.
    Off,
}
/// All recorded engines but `except`, side by side, within `OTHER`.
async fn ask(engines: &Engines, store: &Store, known: &Known, except: Option<&Which>) -> BTreeMap<Which, Look> {
    let recorded = known.engines().into_iter().filter(|(which, _)| Some(which) != except);
    let looks = recorded.map(|(which, places)| async move {
        let look = async {
            let mut off = 0;
            for place in &places {
                match engines.is_off(place).await {
                    Ok(true) => off += 1,
                    Ok(false) if engines.would_start(place).await.is_ok_and(|would| !would) => {
                        if let Some(answer) = answer(engines, place, &which.engine_id, store, known).await {
                            return answer;
                        }
                    }
                    // Asking it could start it.
                    Ok(false) | Err(_) => {}
                }
            }
            if off == places.len() { Look::Off } else { Look::Silent }
        };
        let look = tokio::time::timeout(OTHER, look).await.unwrap_or(Look::Silent);
        (which, look)
    });
    join_all(looks).await.into_iter().collect()
}
/// The recorded engines that are off, by all places that lead to them, of those
/// that may run something. Asks none.
async fn off(engines: &Engines, known: &Known) -> BTreeMap<Which, Look> {
    let is_on = |which: &Which| {
        let mut on = known.services.iter().filter(|service| !matches!(service.on, Ok(None)));
        on.any(|service| service.holdings.as_ref().is_none_or(|holdings| Which::of(holdings) == *which))
    };
    let looks = known.engines().into_iter().filter(|(which, _)| is_on(which)).map(|(which, places)| async move {
        let look = async {
            for place in places {
                if !matches!(engines.is_off(place).await, Ok(true)) {
                    return None;
                }
            }
            Some((which, Look::Off))
        };
        tokio::time::timeout(OTHER, look).await.ok().flatten()
    });
    join_all(looks).await.into_iter().flatten().collect()
}
async fn answer(engines: &Engines, place: &Place, id: &str, store: &Store, known: &Known) -> Option<Look> {
    let engine = engines.engine(place).ok()?;
    let described = engine.describe().await.ok().filter(|described| described.id == id)?;
    let (running, names) = running(&engine, store, known).await.ok()?;
    Some(Look::Answers { total_bytes: described.total_memory_bytes, running, names })
}

/// The engine of the service that would start, and the kernel under it.
struct Ground<'a> {
    which: &'a Which,
    boot_id: &'a str,
    total_bytes: u64,
    available_bytes: u64,
    /// The same of Windows, where services run on that.
    windows_bytes: Option<u64>,
    running: &'a [Runs],
}
/// A member of `runningProfiles`: a service that is in the sum.
struct Row {
    name: String,
    /// `None`: its container has no limit.
    memory_mib: Option<u64>,
    /// Seen in its engine, not only recorded.
    verified: bool,
}
/// Whether `service` with `spec` may start on `ground`, beside what runs there
/// and in `others`. `Err`: that cannot be told, because of a damaged on-record
/// of a service that this engine does not have.
fn weigh(
    service: Service<'_>,
    spec: &Spec,
    limits: &policy::Limits,
    known: &Known,
    ground: &Ground<'_>,
    others: &BTreeMap<Which, Look>,
) -> Result<Verdict> {
    let own: Vec<_> = ground.running.iter().map(Runs::counted).collect();
    let mut rows: Vec<_> = own.iter().filter(|runs| !(runs.owned && runs.service == service.name)).map(row).collect();

    let mut answers = Vec::new();
    for (which, look) in others.iter().filter(|(which, _)| *which != ground.which) {
        if let Look::Answers { running, .. } = look {
            let running: Vec<_> = running.iter().map(Runs::counted).collect();
            let boot_id = known.kernel(which, ground.boot_id);
            if boot_id == ground.boot_id {
                rows.extend(running.iter().map(row));
            }
            answers.push((boot_id, running));
        }
    }

    let is_wsl = |holdings: &Option<Holdings>| {
        holdings.as_ref().is_some_and(|holdings| matches!(holdings.place, Place::Wsl { .. }))
    };
    let in_wsl = known.services.iter().any(|one| one.name == service.name && is_wsl(&one.holdings));
    let mut records = Vec::new();
    for other in known.services.iter().filter(|other| other.name != service.name) {
        let on = match &other.on {
            Ok(Some(on)) => on,
            Ok(None) => continue,
            // What this engine runs of it has been counted.
            Err(_) if other.holdings.as_ref().is_some_and(|holdings| Which::of(holdings) == *ground.which) => continue,
            Err(failure) => {
                return Err(Failure {
                    message: format!(
                        "whether service {} is on cannot be told: {}; vm stop --profile {0} ends it",
                        other.name, failure.message
                    ),
                    ..failure.clone()
                });
            }
        };
        // All distributions have one kernel, so what ran under another one ended
        // when WSL did.
        if in_wsl && matches!(on.place, Place::Wsl { .. }) && on.boot_id != ground.boot_id {
            continue;
        }
        let which = Which::on(on);
        if which != *ground.which && matches!(others.get(&which), Some(Look::Silent)) {
            records.push(accounting::Record { boot_id: &on.boot_id, memory_mib: on.memory_mib });
            if on.boot_id == ground.boot_id {
                rows.push(Row { name: other.name.clone(), memory_mib: Some(on.memory_mib.into()), verified: false });
            }
        }
    }
    rows.sort_by(|one, other| one.name.cmp(&other.name));

    let others: Vec<_> = answers
        .iter()
        .map(|(boot_id, running)| Other::Answers { boot_id, running })
        .chain([Other::Silent { recorded: &records }])
        .collect();
    let kernel = Kernel {
        boot_id: ground.boot_id,
        total_bytes: Some(ground.total_bytes),
        available_bytes: Some(ground.available_bytes),
    };
    let computer = match service.store.system {
        System::Linux => Computer::Linux,
        System::Windows => Computer::Windows { available_bytes: ground.windows_bytes },
    };
    let measured = measure(service.name, spec.wanted.memory_mib, &kernel, Some(&own), &others, computer);
    Ok(decide(service.name, spec, limits, &measured, &rows))
}
fn row(running: &Running<'_>) -> Row {
    let limit = Some(running.limit_bytes).filter(|limit| *limit != 0);
    Row { name: running.service.to_owned(), memory_mib: limit.map(|bytes| bytes.div_ceil(1 << 20)), verified: true }
}
fn decide(
    name: &str,
    spec: &Spec,
    limits: &policy::Limits,
    measured: &Measured,
    running: &[Row],
) -> Verdict {
    let snapshot = Snapshot {
        pressure: measured.pressure.map(|pressure| match pressure {
            accounting::Pressure::Normal => policy::Pressure::Normal,
            accounting::Pressure::Critical => policy::Pressure::Critical,
        }),
        total_memory_mib: measured.total_mib,
        running_memory_mib: measured.running_mib,
        load: None,
        logical_cpus: None,
        power: None,
        battery: None,
    };
    let reasons = limits.refusals(&snapshot, spec.wanted.memory_mib);
    if reasons.is_empty() {
        return Ok(Memory { total_mib: measured.total_mib, running_mib: measured.running_mib });
    }
    Err(refusal(name, spec, limits, measured, reasons, running))
}
/// Its members are those of `refusal_json` in host/core/admission.c.
fn refusal(
    name: &str,
    spec: &Spec,
    limits: &policy::Limits,
    measured: &Measured,
    reasons: Vec<&'static str>,
    running: &[Row],
) -> Value {
    let pressure = measured.pressure.map(word);
    let values = json!({
        "memoryPressure": pressure,
        "totalMemoryMiB": measured.total_mib,
        "runningMemoryMiB": measured.running_mib,
        "loadAverage1m": null,
        "logicalCpus": null,
        "powerSource": null,
        "batteryPercent": null,
    });
    let unread: Vec<_> =
        ["memoryPressure", "totalMemoryMiB", "runningMemoryMiB", "loadAverage1m", "logicalCpus", "powerSource", "batteryPercent"]
            .into_iter()
            .filter(|key| values[key].is_null())
            .collect();
    let bounds = limits.measured();
    let running: Vec<_> = running
        .iter()
        .map(|row| json!({"name": row.name, "memoryMiB": row.memory_mib, "verified": row.verified}))
        .collect();
    json!({
        "admission": "refused",
        "profile": name,
        "request": {"cpus": spec.wanted.cpus, "memoryMiB": spec.wanted.memory_mib},
        "reasons": reasons,
        "unread": unread,
        "measured": values,
        "limits": {
            "memoryReserveMiB": limits.memory_reserve_mib(),
            "memoryPressure": if bounds.refuses_at_warn { "warn" } else { "critical" },
            "maxLoadPerCpu": bounds.max_load_per_cpu.is_finite().then_some(bounds.max_load_per_cpu),
            "minBatteryPercent": bounds.min_battery_percent,
        },
        "runningProfiles": running,
    })
}
fn word(pressure: accounting::Pressure) -> &'static str {
    match pressure {
        accounting::Pressure::Normal => "normal",
        accounting::Pressure::Critical => "critical",
    }
}
/// A refusal in words, for the message beside it.
pub fn sentence(refusal: &Value) -> String {
    let asked = &refusal["request"]["memoryMiB"];
    let measured = &refusal["measured"];
    let reasons = refusal["reasons"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let running = || refusal["runningProfiles"].as_array().into_iter().flatten();
    let unlimited: Vec<_> = running().filter(|row| row["memoryMiB"].is_null()).filter_map(|row| row["name"].as_str()).collect();
    let mut words: Vec<_> = reasons
        .map(|reason| match reason {
            "measurementFailed" if !unlimited.is_empty() => format!(
                "the memory of the running services cannot be summed up, since a container with the labels of {} has no memory limit",
                unlimited.join(", ")
            ),
            "measurementFailed" => "its memory cannot be measured".to_owned(),
            // Only the first look at Windows judges without the engine.
            "memoryPressure" if measured["totalMemoryMiB"].is_null() => {
                format!("Windows has less than the {asked} MiB of this service available")
            }
            "memoryPressure" => {
                format!("less than the {asked} MiB of this service are available beside what the others may still use")
            }
            "memory" => format!(
                "the {} MiB of the running services and its {asked} MiB exceed the {} MiB of memory less the {} MiB reserve (HAMN_ADMISSION_MEMORY_RESERVE_MIB)",
                measured["runningMemoryMiB"], measured["totalMemoryMiB"], refusal["limits"]["memoryReserveMiB"]
            ),
            other => other.to_owned(),
        })
        .collect();
    let running: Vec<_> = running().filter_map(|row| row["name"].as_str()).collect();
    words.push(if running.is_empty() {
        "no other service runs".into()
    } else {
        format!("running services: {}", running.join(", "))
    });
    words.join("; ")
}
/// `Err`: why it was not judged. To find out would start something.
pub type Foretold = std::result::Result<Verdict, String>;

/// For `vm list` and `vm status`, of services that are off.
#[derive(Default)]
pub struct Outlook {
    /// What a wake would be told now. Absent: no engine told in time.
    pub wakes: BTreeMap<String, Foretold>,
    /// The containers that run all the same, mostly none (requirement 13.11).
    /// Absent: something may run, and its engine did not tell.
    pub running: Names,
}
/// From one look at the engines, within 2 s. Runs no helper and starts no
/// distribution. Waits for no lock, so a service that starts at this moment can
/// be missing in it.
pub async fn outlook(engines: &Engines, store: &Store, names: &[String]) -> Outlook {
    let known = match Known::read(store) {
        Ok(known) => known,
        Err(failure) => {
            let wakes = names.iter().map(|name| (name.clone(), Err(failure.message.clone())));
            return Outlook { wakes: wakes.collect(), ..Outlook::default() };
        }
    };
    let looks = match store.system {
        System::Linux => ask(engines, store, &known, None).await,
        // No engine there has the kernel of this computer, and one that is only
        // asked for nothing would still be started or kept on.
        System::Windows => off(engines, &known).await,
    };
    let available_bytes = available();
    let judged = |name: &String| {
        let service = store.service(name).ok()?;
        let (spec, limits) = (service.spec().ok()??, recorded(service).ok()?.limits);
        Some(would(service, &spec, &limits, &known, &looks, available_bytes))
    };
    let runs = |name: &String| {
        let service = known.services.iter().find(|service| service.name == *name)?;
        let look = service.holdings.as_ref().and_then(|holdings| looks.get(&Which::of(holdings)));
        match look {
            Some(Look::Answers { names, .. }) => Some(names.get(name).cloned().unwrap_or_default()),
            Some(Look::Off) => Some(Vec::new()),
            // It is recorded before a container starts and until all have ended.
            Some(Look::Silent) | None => matches!(service.on, Ok(None)).then(Vec::new),
        }
    };
    Outlook {
        wakes: names.iter().filter_map(|name| Some((name.clone(), judged(name)?))).collect(),
        running: names.iter().filter_map(|name| Some((name.clone(), runs(name)?))).collect(),
    }
}
const ELSEWHERE: &str = "its Docker Engine may run on another kernel, whose memory only a container there can read";
/// The same for a start of `spec` with `limits` in the recorded engine.
pub async fn foretell(
    engines: &Engines,
    service: Service<'_>,
    spec: &Spec,
    limits: &policy::Limits,
) -> Foretold {
    // As in `outlook`: no engine there has the kernel of this computer.
    if service.store.system == System::Windows {
        return Err(ELSEWHERE.into());
    }
    let known = Known::read(service.store).map_err(|failure| failure.message)?;
    let looks = ask(engines, service.store, &known, None).await;
    would(service, spec, limits, &known, &looks, available())
}
fn would(
    service: Service<'_>,
    spec: &Spec,
    limits: &policy::Limits,
    known: &Known,
    looks: &BTreeMap<Which, Look>,
    available_bytes: Option<u64>,
) -> Foretold {
    let holdings = service.holdings().map_err(|failure| failure.message)?;
    let holdings = holdings.ok_or("nothing is known of its Docker Engine before the registration")?;
    if holdings.shared_kernel.as_ref() != Some(&known.boot) {
        // Also one that was not looked at since this computer started.
        return Err(ELSEWHERE.into());
    }
    let which = Which::of(&holdings);
    let Some(Look::Answers { total_bytes, running, .. }) = looks.get(&which) else {
        return Err("its Docker Engine is off or did not answer".into());
    };
    let available_bytes = available_bytes.ok_or("the free memory of this computer cannot be read")?;
    let (total_bytes, which) = (*total_bytes, &which);
    let ground = Ground { which, boot_id: &known.boot, total_bytes, available_bytes, windows_bytes: None, running };
    weigh(service, spec, limits, known, &ground, looks).map_err(|failure| failure.message)
}
/// The four `HAMN_ADMISSION_*` of this process; `invalidRequest` for one that
/// is wrong or that this system cannot measure (requirement 13.19).
pub fn settings() -> Result<Settings> {
    let mut texts = BTreeMap::new();
    for name in NAMES {
        if let Some(value) = std::env::var_os(name) {
            let value =
                value.into_string().map_err(|_| Failure::new("invalidRequest", format!("{name} is not UTF-8")))?;
            texts.insert(name.to_owned(), value);
        }
    }
    parse(texts, if cfg!(windows) { System::Windows } else { System::Linux })
}
/// Those that the service has now, for a wake and for the way back of a
/// replacement. `recordInvalid`: a limit that is not understood is not left out.
pub fn recorded(service: Service<'_>) -> Result<Settings> {
    let texts = service.read::<BTreeMap<String, String>>(Record::Admission)?.unwrap_or_default();
    parse(texts, service.store.system).map_err(|failure| Failure {
        code: "recordInvalid".into(),
        message: format!(
            "the recorded limits of service {0} cannot be used: {1}; after vm stop, vm start --profile {0} writes them again",
            service.name, failure.message
        ),
        ..failure
    })
}
const NAMES: [&str; 4] = [
    "HAMN_ADMISSION_MEMORY_RESERVE_MIB",
    "HAMN_ADMISSION_MEMORY_PRESSURE",
    "HAMN_ADMISSION_MAX_LOAD_PER_CPU",
    "HAMN_ADMISSION_MIN_BATTERY_PERCENT",
];
fn parse(texts: BTreeMap<String, String>, system: System) -> Result<Settings> {
    let mut given = NAMES.map(|_| None);
    for (name, text) in &texts {
        let at = NAMES.iter().position(|known| known == name);
        let at = at.ok_or_else(|| Failure::new("invalidRequest", format!("{name:?} is no limit")))?;
        let text = CString::new(text.as_str());
        given[at] = Some(text.map_err(|_| Failure::new("invalidRequest", format!("{name} has a NUL")))?);
    }
    let [reserve, pressure, load, battery] = given;
    let limits = policy::Limits::parse(policy::Settings {
        memory_reserve_mib: reserve.as_deref(),
        memory_pressure: pressure.as_deref(),
        max_load_per_cpu: load.as_deref(),
        min_battery_percent: battery.as_deref(),
    })
    .map_err(|error| Failure::new("invalidRequest", not_valid(error).message))?;
    let unmeasured = limits::unmeasured(system, &limits.measured());
    if !unmeasured.is_empty() {
        return Err(Failure::new(
            "invalidRequest",
            format!("{} cannot be measured on this system; unset it", unmeasured.join(" and ")),
        ));
    }
    Ok(Settings { limits, texts })
}
#[derive(Clone)]
pub struct Settings {
    pub limits: policy::Limits,
    /// Name to value, as given; what is unset is absent.
    pub texts: BTreeMap<String, String>,
}

#[cfg(test)]
#[path = "admission_live.rs"]
mod live;
#[cfg(test)]
#[path = "admission_tests.rs"]
mod tests;
