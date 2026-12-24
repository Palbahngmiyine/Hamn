//! Whether the memory is there: what is measured, under which lock, and the
//! record that promises it. The decision itself is `policy::Limits`.
//! A refusal is the object of macOS.
use super::{
    clock,
    engine::Engines,
    policy::{
        self, Snapshot,
        accounting::{self, Computer, Kernel, Measured, Other, Running, measure},
        limits,
        system::System,
    },
    probe::{self, Site},
    spec::Spec,
    store::{LockName, On, Record, Service, Store},
    wake::not_valid,
};
use crate::{
    model::{Failure, Result},
    private_files::Lock,
};
use futures_util::future::join_all;
use serde_json::{Value, json};
use std::{collections::BTreeMap, ffi::CString, time::Duration};
use tokio_util::sync::CancellationToken;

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
/// it returns `Ok(Ok(_))`.
pub async fn promise(
    _engines: &Engines,
    service: Service<'_>,
    site: &Site,
    spec: &Spec,
) -> Result<std::result::Result<Promise, Value>> {
    let limits = recorded(service)?.limits;
    let lock = one_at_a_time(service.store).await?;
    if let Err(refusal) = judge(service, site, spec, &limits).await? {
        return Ok(Err(refusal));
    }
    let on = On {
        schema_version: 1,
        place: service
            .holdings()?
            .ok_or_else(|| Failure::new("recordInvalid", "no engine is recorded"))?
            .place,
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
pub async fn look(
    _engines: &Engines,
    service: Service<'_>,
    site: &Site,
    spec: &Spec,
    limits: &policy::Limits,
) -> Result<std::result::Result<(), Value>> {
    let _one = one_at_a_time(service.store).await?;
    judge(service, site, spec, limits).await
}
async fn one_at_a_time(store: &Store) -> Result<Lock> {
    store.lock(LockName::Admission, Duration::from_secs(60), &CancellationToken::new()).await
}
fn boot() -> Result<String> {
    clock::boot().map_err(|error| Failure::new("operationFailed", format!("cannot tell the boot: {error}")))
}
/// What another service of this home may use.
struct Row {
    name: String,
    memory_mib: u64,
    /// Seen in its engine, not only recorded.
    verified: bool,
}
/// Admission lock held. The containers of this home in the engine of `site`,
/// and what is recorded as on in others, which are not asked.
async fn judge(
    service: Service<'_>,
    site: &Site,
    spec: &Spec,
    limits: &policy::Limits,
) -> Result<std::result::Result<(), Value>> {
    let (engine, store) = (&site.engine, service.store);
    let (mut ids, mut elsewhere, mut rows) = (Vec::new(), Vec::new(), Vec::new());
    let here = boot()?;
    for name in store.services()? {
        let other = store.service(&name)?;
        // Without its holdings one of this engine counts all the same, by the
        // labels of what runs, as nobody's that a start would replace.
        let mut is_here = name == service.name;
        if let Ok(Some(holdings)) = other.recorded() {
            is_here |= holdings.engine_id == site.described.id;
            ids.extend(holdings.containers.into_values().map(|made| made.id));
        }
        if !is_here
            && let Some(on) = other.read::<On>(Record::On).map_err(|failure| Failure {
                message: format!(
                    "whether service {name} is on cannot be told: {}; vm stop --profile {name} ends it",
                    failure.message
                ),
                ..failure
            })?
            && on.host_boot == here
            && on.engine_id != site.described.id
        {
            rows.push(Row { name, memory_mib: on.memory_mib.into(), verified: false });
            elsewhere.push((on.boot_id, on.memory_mib));
        }
    }
    let measuring = "measure the memory of the running services";
    let listed = engine.containers(&store.home.label()).await.map_err(|fault| fault.failure(measuring))?;
    let counted: Vec<_> = listed
        .iter()
        .filter(|container| container.running)
        .filter_map(|container| {
            let recorded = ids.contains(&container.id);
            Some((container, store.home.counted(&container.name, &container.labels, recorded)?))
        })
        .collect();
    let used = join_all(counted.iter().map(|(container, _)| engine.used_bytes(&container.id))).await;
    let mut own = Vec::new();
    for ((container, what), used) in counted.iter().zip(used) {
        let limit_bytes = container.limits.memory.max(0) as u64;
        own.push(Running {
            id: &container.id,
            service: &what.service,
            owned: what.owned,
            limit_bytes,
            used_bytes: used.map_err(|fault| fault.failure(measuring))?,
        });
        if !(what.owned && what.service == service.name) {
            rows.push(Row { name: what.service.clone(), memory_mib: limit_bytes >> 20, verified: true });
        }
    }
    let recorded: Vec<_> =
        elsewhere.iter().map(|(boot_id, memory_mib)| accounting::Record { boot_id, memory_mib: *memory_mib }).collect();
    let kernel = Kernel {
        boot_id: &site.kernel.boot_id,
        total_bytes: Some(site.described.total_memory_bytes),
        available_bytes: Some(available(service, site).await?),
    };
    let computer = match store.system {
        System::Linux => Computer::Linux,
        System::Windows => Computer::Windows { available_bytes: None },
    };
    let others = [Other::Silent { recorded: &recorded }];
    let measured = measure(service.name, spec.wanted.memory_mib, &kernel, Some(&own), &others, computer);
    Ok(decide(service.name, spec, limits, &measured, &rows))
}
/// `MemAvailable` of the kernel under the engine.
async fn available(service: Service<'_>, site: &Site) -> Result<u64> {
    if site.kernel.here
        && let Ok(text) = std::fs::read_to_string("/proc/meminfo")
        && let Some(bytes) = accounting::available_bytes(&text)
    {
        return Ok(bytes);
    }
    Ok(probe::machine(&site.engine, service, &site.helper).await?.available_bytes)
}
/// The members of a refusal are those of `refusal_json` in host/core/admission.c.
fn decide(
    name: &str,
    spec: &Spec,
    limits: &policy::Limits,
    measured: &Measured,
    running: &[Row],
) -> std::result::Result<(), Value> {
    let pressure = measured.pressure.map(|pressure| match pressure {
        accounting::Pressure::Normal => (policy::Pressure::Normal, "normal"),
        accounting::Pressure::Critical => (policy::Pressure::Critical, "critical"),
    });
    let snapshot = Snapshot {
        pressure: pressure.map(|(pressure, _)| pressure),
        total_memory_mib: measured.total_mib,
        running_memory_mib: measured.running_mib,
        load: None,
        logical_cpus: None,
        power: None,
        battery: None,
    };
    let reasons = limits.refusals(&snapshot, spec.wanted.memory_mib);
    if reasons.is_empty() {
        return Ok(());
    }
    let values = json!({
        "memoryPressure": pressure.map(|(_, word)| word),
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
    Err(json!({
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
    }))
}
/// A refusal in words, for the message beside it.
pub fn sentence(refusal: &Value) -> String {
    let asked = &refusal["request"]["memoryMiB"];
    let measured = &refusal["measured"];
    let reasons = refusal["reasons"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let mut words: Vec<_> = reasons
        .map(|reason| match reason {
            "measurementFailed" => "its memory cannot be measured".to_owned(),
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
    let running = refusal["runningProfiles"].as_array().into_iter().flatten();
    let running: Vec<_> = running.filter_map(|row| row["name"].as_str()).collect();
    words.push(if running.is_empty() {
        "no other service runs".into()
    } else {
        format!("running services: {}", running.join(", "))
    });
    words.join("; ")
}
/// For `vm list` and `vm status`: what a wake of each would be told now, from
/// one look at the engines, within 2 s. Runs no helper and starts no
/// distribution; a service that cannot be judged without is absent.
pub async fn outlook(
    _engines: &Engines,
    _store: &Store,
    _names: &[String],
) -> BTreeMap<String, std::result::Result<(), Value>> {
    todo!()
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
/// Those that the service has now, for the way back of a replacement.
pub fn recorded(service: Service<'_>) -> Result<Settings> {
    parse(service.read(Record::Admission)?.unwrap_or_default(), service.store.system)
}
const NAMES: [&str; 4] = [
    "HAMN_ADMISSION_MEMORY_RESERVE_MIB",
    "HAMN_ADMISSION_MEMORY_PRESSURE",
    "HAMN_ADMISSION_MAX_LOAD_PER_CPU",
    "HAMN_ADMISSION_MIN_BATTERY_PERCENT",
];
fn parse(texts: BTreeMap<String, String>, system: System) -> Result<Settings> {
    let text = |name: &str| texts.get(name).and_then(|text| CString::new(text.as_str()).ok());
    let [reserve, pressure, load, battery] = NAMES.map(text);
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
#[path = "admission_tests.rs"]
mod tests;
