//! What `vm status` and `vm list` say, in the members of macOS
//! (host/service/observe.h) and with those that only an engine has. Reads
//! records, the opener and, for the outlook on a wake, the engine. Changes
//! nothing but what requirement 5.6 has `vm list` remove. Safe to drop at
//! every await.
use super::{
    address::{Openers, Run, Seen},
    admission::{self, Foretold, Outlook, Verdict},
    clock,
    driver::Report,
    engine::Engines,
    policy::{Definition, Limits, Listen, identity::Object, system::System},
    spec::Spec,
    store::{End, Holdings, Kind, Outcome, Record, Replacement, Service, Store},
    switch::{self, Started},
    wake::{self, Context},
    wsl,
};
use crate::{
    model::{Failure, Result},
    query_process,
};
use futures_util::future::{join_all, join3};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, timeout, timeout_at};

/// For all that one answer asks of systemd, the runs and the engine.
const LOOK: Duration = Duration::from_secs(3);

/// Within `LOOK`; what did not answer is `unknown` with a reason. Also of a
/// service whose records are damaged or of another home (`Service::recorded`).
/// `started`: adds what `Started::tell_targets` tells and the `warnings` of a
/// `vm start`.
pub async fn status(context: &Context, openers: &Openers, started: Option<&Started>) -> Result<Value> {
    let (service, store) = (context.service(), &context.store);
    let until = Instant::now() + LOOK;
    let read = read(service).ok_or_else(|| switch::missing(&context.name))?;
    // Unreadable: the row says so.
    let connects = read.as_ref().map(|(_, spec)| spec.connects.clone()).unwrap_or_default();
    let targets = join_all(connects.iter().map(|name| target(store, openers, name, until)));
    // Requirement 15.4. No answer of WSL is nobody's failure here.
    let beside = async {
        if store.system != System::Windows {
            return None;
        }
        context.engines.windows.beside(&context.name, until).await.as_ref().map(wsl::beside)
    };
    let drawn = draw(store, &context.engines, openers, vec![(&context.name, read)], true, until);
    let (drawn, targets, beside) = join3(drawn, targets, beside).await;
    let Drawn { mut row, spec, report } =
        drawn.into_iter().next().ok_or_else(|| switch::missing(&context.name))?;
    let counts = report.and_then(|report| report.counts);
    if spec.is_some() {
        let counted = |name: &str| counts.as_ref()?.targets.iter().find(|target| target.name == name);
        row["targets"] = targets
            .into_iter()
            .zip(&connects)
            .map(|((state, address), name)| {
                let told = counted(name);
                json!({
                    "name": name,
                    "state": state,
                    "address": address,
                    "openConnections": told.map(|told| told.open),
                    "waitingConnections": told.map(|told| told.waiting),
                    "totalConnections": told.map(|told| told.total),
                    "failedConnections": told.map(|told| told.failed),
                    "lastActivityMs": told.and_then(|told| told.last_activity_ms),
                    "lastFailure": told.and_then(|told| told.last_failure.as_deref()),
                })
            })
            .collect();
        row["from"] = counts.as_ref().map_or(Value::Null, |counts| {
            counts.from.iter().map(|(name, open)| json!({"name": name, "openConnections": open})).collect()
        });
        // `null`: one that cannot be read might be one.
        row["usedBy"] = json!(store.set().ok().and_then(|set| set.users(&context.name).ok()));
        row["replacement"] = replacement(service);
    }
    // Where the engine keeps the contents is not told to who only uses it.
    row["hostFreeMiB"] = Value::Null;
    let operation = service.operation();
    row["lastOperation"] = match operation.time_ms {
        0 => Value::Null,
        time => {
            let mut told = json!({
                "schemaVersion": operation.schema_version,
                "operation": operation.operation,
                "phase": operation.phase,
                "status": operation.status,
                "timeMs": time,
            });
            if let Some(End { exit_code, error }) = operation.end {
                (told["exitCode"], told["error"]) = (exit_code.into(), error.into());
            }
            told
        }
    };
    let mut warnings = still_running(&context.name, &row, store.system);
    // Requirement 14.2. Of an address that is not open the record names who
    // opened it last.
    let is_open = row["state"] != "stopped" && row["state"] != "closed";
    if is_open && row["openedBy"] == json!(Kind::Resident) {
        warnings.push("hamn service-host keeps this address open; when that process ends, no service of this home wakes until the next vm start".into());
    }
    warnings.extend(beside);
    if let Some(started) = started {
        started.tell_targets(&mut row);
        warnings.extend(started.warnings.iter().cloned());
    }
    row["warnings"] = json!(warnings);
    Ok(row)
}
/// Requirement 13.11: `left` in words.
fn still_running(name: &str, row: &Value, system: System) -> Vec<String> {
    let left = &row["left"];
    let containers = left["containers"].as_array().into_iter().flatten().filter_map(Value::as_str);
    let mut told: Vec<_> = containers
        .map(|container| format!("container {container} still runs, and service {name} is off; vm stop --profile {name} ends it"))
        .collect();
    if left["error"].is_string() {
        let not_checked = format!("whether something of service {name} still runs was not checked");
        told.push(if row["engine"].is_null() {
            format!("{not_checked}: its Docker Engine is not known")
        } else if system == System::Windows {
            format!("{not_checked}: hamn does not ask an engine on Windows for this; vm stop --profile {name} ends what runs")
        } else {
            format!("{not_checked}: its Docker Engine did not answer; when it does, vm stop --profile {name} ends what runs")
        });
    }
    told
}
/// One look at the engines for all rows. No service: an empty array, and no
/// file or directory is made.
pub async fn list(store: &Arc<Store>, engines: &Engines, openers: &Openers) -> Result<Value> {
    // What it cannot close now it finds again the next time. systemd goes on
    // with a stop that nobody waits for.
    match timeout(LOOK, openers.sweep(store)).await {
        Ok(Err(failure)) => query_process::report(failure.message),
        Err(_) => query_process::report("the address of a service that is gone is still being closed".into()),
        Ok(Ok(())) => {}
    }
    let names = store.services()?;
    let services = names.iter().filter_map(|name| Some((name.as_str(), read(Service { store, name })?))).collect();
    let rows = draw(store, engines, openers, services, false, Instant::now() + LOOK).await;
    Ok(rows.into_iter().map(|drawn| drawn.row).collect())
}

struct Drawn {
    row: Value,
    /// `None`: it cannot be read, and the row says why.
    spec: Option<Spec>,
    report: Option<Report>,
}
/// Of one config.yaml: a `vm apply` can write another one at any moment. `None`:
/// not registered.
fn read(service: Service<'_>) -> Option<Read> {
    match (service.is_registered(), wake::stored(service)) {
        (Ok(false), _) | (_, Ok(None)) => None,
        (Ok(true), Ok(Some(read))) => Some(Ok(read)),
        (Err(failure), _) | (_, Err(failure)) => Some(Err(failure)),
    }
}
type Read = Result<(Definition, Spec)>;
/// A row for each. `detailed`: with what only `vm status`
/// has of the records.
async fn draw(
    store: &Arc<Store>,
    engines: &Engines,
    openers: &Openers,
    services: Vec<(&str, Read)>,
    detailed: bool,
    until: Instant,
) -> Vec<Drawn> {
    let rows = services.into_iter().map(async |(name, read)| {
        let service = Service { store, name };
        let drawn = read.and_then(|(definition, spec)| {
            settings(service, &definition, &spec, detailed).map(|row| (row, spec))
        });
        let (mut row, spec) = match drawn {
            Ok(drawn) => drawn,
            Err(failure) => {
                let row = json!({
                    "kind": "Service",
                    "name": name,
                    "state": "unknown",
                    "directory": service.dir(),
                    "configurationError": failure.message,
                });
                return Drawn { row, spec: None, report: None };
            }
        };
        let Look { state, reason, report } = look(service, &spec, store, openers, until).await;
        let counts = report.as_ref().and_then(|report| report.counts.as_ref());
        row["openConnections"] = json!(counts.map(|counts| counts.open));
        row["lastActivityMs"] = json!(counts.map(|counts| counts.last_activity_ms).filter(|time| *time > 0));
        row["readySinceMs"] = json!(report.as_ref().and_then(|report| report.ready_since_ms));
        (row["state"], row["reason"]) = (state.into(), reason.into());
        Drawn { row, spec: Some(spec), report }
    });
    let mut rows: Vec<Drawn> = join_all(rows).await;
    of_engines(store, engines, openers, &mut rows, until).await;
    rows
}
fn is_off(state: &str) -> bool {
    matches!(state, "asleep" | "stopped" | "closed")
}

/// `wake`: whether one would be admitted now. `left`: what of the service runs
/// all the same. Both `null` for a service that is on or may be. One look at the
/// engines for all, and none when all are on.
async fn of_engines(
    store: &Arc<Store>,
    engines: &Engines,
    openers: &Openers,
    rows: &mut [Drawn],
    until: Instant,
) {
    let (mut asked, mut names) = (Vec::new(), Vec::new());
    for Drawn { row, spec, .. } in rows {
        (row["wake"], row["left"]) = (Value::Null, Value::Null);
        if let Some(spec) = spec.as_ref().filter(|_| row["state"].as_str().is_some_and(is_off)) {
            names.push(spec.name.clone());
            asked.push((row, spec));
        }
    }
    if names.is_empty() {
        return;
    }
    let Outlook { wakes, running } =
        timeout_at(until, admission::outlook(engines, store, &names)).await.unwrap_or_default();
    join_all(asked.into_iter().map(async |(row, spec)| {
        let service = Service { store, name: &spec.name };
        row["wake"] = match admission::recorded(service) {
            Err(failure) => json!({"error": failure.message}),
            Ok(_) => wake(service, wakes.get(&spec.name)),
        };
        let containers = running.get(&spec.name);
        // One that woke between the two looks is not left over.
        if containers.is_some_and(|containers| !containers.is_empty())
            && !is_off(&look(service, spec, store, openers, until).await.state)
        {
            return;
        }
        row["left"] = json!({"containers": containers.map_or(&[][..], Vec::as_slice)});
        if containers.is_none() {
            row["left"]["error"] = "notChecked".into();
        }
    }))
    .await;
}
fn wake(service: Service<'_>, outlook: Option<&Foretold>) -> Value {
    let told = |reasons: &Value, running: Value, total: Value| {
        json!({
            "admitted": outlook.and_then(|outlook| outlook.as_ref().ok()).map(Verdict::is_ok),
            "reasons": reasons,
            "runningMemoryMiB": running,
            "totalMemoryMiB": total,
        })
    };
    match outlook {
        Some(Ok(Ok(memory))) => told(&json!([]), json!(memory.running_mib), json!(memory.total_mib)),
        Some(Ok(Err(refusal))) => {
            let measured = |name: &str| refusal["measured"][name].clone();
            told(&refusal["reasons"], measured("runningMemoryMiB"), measured("totalMemoryMiB"))
        }
        unknown => {
            let why = unknown.and_then(|unknown| unknown.as_ref().err());
            let mut wake = told(&json!([]), Value::Null, Value::Null);
            wake["error"] = "notChecked".into();
            wake["reason"] = why.map_or("the Docker Engine did not answer in time", String::as_str).into();
            let last = service.read::<Outcome>(Record::Outcome).ok().flatten();
            wake["lastCheckedMs"] = last.and_then(|last| last.judged_ms).into();
            wake
        }
    }
}

struct Look {
    state: String,
    reason: Option<String>,
    report: Option<Report>,
}
async fn look(service: Service<'_>, spec: &Spec, store: &Arc<Store>, openers: &Openers, until: Instant) -> Look {
    let asked = async {
        // After a damaged record two can be asked, and one has it.
        for opener in openers.of(service, store) {
            match opener.seen(service, spec).await? {
                Seen::Closed => {}
                seen => return Ok(seen),
            }
        }
        Result::Ok(Seen::Closed)
    };
    let is = |state: &str, reason: Option<String>| Look { state: state.into(), reason, report: None };
    match timeout_at(until, asked).await {
        Ok(Ok(Seen::Closed)) => is("stopped", None),
        Ok(Ok(Seen::Lost(reason))) => is("closed", Some(format!("{reason}; vm start opens it again"))),
        Ok(Ok(Seen::Open(Run::Asleep))) => is("asleep", None),
        Ok(Ok(Seen::Open(Run::Changing | Run::Silent))) => {
            is("unknown", Some("a run begins or ends and does not answer yet".into()))
        }
        Ok(Ok(Seen::Open(Run::On(report)))) => {
            Look { state: report.state.clone(), reason: None, report: Some(report) }
        }
        Ok(Err(failure)) => is("unknown", Some(failure.message)),
        Err(_) => is("unknown", Some(format!("no answer within {} s", LOOK.as_secs()))),
    }
}
/// The state and the address of a service that another one connects to.
async fn target(store: &Arc<Store>, openers: &Openers, name: &str, until: Instant) -> (String, Option<String>) {
    let service = Service { store, name };
    match service.spec() {
        Ok(None) => ("missing".into(), None),
        Err(_) => ("unknown".into(), None),
        Ok(Some(spec)) => (look(service, &spec, store, openers, until).await.state, spec.listen.map(address)),
    }
}

/// The settings without a value of `env`, `secretEnv` or `image.build.args`.
pub fn shown(definition: &Definition) -> Result<Value> {
    let text = definition.json().map_err(|_| Failure::new("operationFailed", "out of memory"))?;
    let mut shown: Value = serde_json::from_slice(text.as_bytes())
        .map_err(|error| Failure::new("operationFailed", format!("the settings are no JSON: {error}")))?;
    // A value can hold a credential, and is for the build only.
    if let Some(args) = shown["image"]["build"].get_mut("args") {
        *args = args.as_object().into_iter().flatten().map(|(name, _)| name.as_str()).collect();
    }
    Ok(shown)
}
/// What the records say.
fn settings(service: Service<'_>, definition: &Definition, spec: &Spec, detailed: bool) -> Result<Value> {
    let mut shown = shown(definition)?;
    if let Some(members) = shown.as_object_mut() {
        members.remove("name");
    }
    let mut row = json!({
        "kind": "Service",
        "name": service.name,
        "directory": service.dir(),
        "address": spec.listen.map(address),
        "atLogin": spec.at_login,
    });
    for member in ["protocol", "port", "image", "cpus", "memoryMiB", "rootGiB", "idleSeconds", "data", "connects"] {
        row[member] = shown[member].clone();
    }
    if let Some(build) = row["image"]["build"].as_object_mut() {
        build.retain(|member, _| matches!(member.as_str(), "context" | "dockerfile"));
    }
    row["image"]["id"] = spec.image_id.as_str().into();
    if row["connects"].is_null() {
        row["connects"] = json!([]);
    }
    if row["data"].is_object() {
        row["data"]["path"] = service.names().name(&Object::Volume).into();
    }
    row["lastResult"] = last_result(service, spec.port, detailed);
    held(service, &mut row);
    if detailed {
        row["definitionVersion"] = spec.version.as_str().into();
        row["definition"] = shown;
        row["limits"] = admission::recorded(service).map_or(Value::Null, |settings| limits(&settings.limits));
    }
    Ok(row)
}
/// Of service-engine.json: what macOS has no word for.
fn held(service: Service<'_>, row: &mut Value) {
    let holdings = match service.holdings().and_then(|holdings| holdings.ok_or_else(|| service.no_holdings()).map(Some)) {
        Ok(holdings) => holdings,
        Err(failure) => {
            row["recordError"] = failure.message.into();
            None
        }
    };
    let holdings = holdings.as_ref();
    row["engine"] = holdings.map_or(Value::Null, engine);
    row["openedBy"] = json!(holdings.and_then(|holdings| holdings.opener));
    row["notApplied"] = holdings.map_or_else(|| json!([]), not_applied);
    row["rootDiskLostMs"] = json!(holdings.and_then(|holdings| holdings.root_disk_lost_ms));
}
pub fn engine(holdings: &Holdings) -> Value {
    // Whether another kernel was seen is not recorded.
    let same = holdings.shared_kernel.is_some() && holdings.shared_kernel == clock::boot().ok();
    json!({"place": holdings.place.to_string(), "sameKernel": same.then_some(true)})
}
pub fn not_applied(holdings: &Holdings) -> Value {
    let settings = holdings.not_applied.iter();
    settings.map(|(setting, instead)| json!({"setting": setting, "applied": instead})).collect()
}
/// As in a refusal.
fn limits(limits: &Limits) -> Value {
    let bounds = limits.measured();
    json!({
        "memoryReserveMiB": limits.memory_reserve_mib(),
        "memoryPressure": if bounds.refuses_at_warn { "warn" } else { "critical" },
        "maxLoadPerCpu": bounds.max_load_per_cpu.is_finite().then_some(bounds.max_load_per_cpu),
        "minBatteryPercent": bounds.min_battery_percent,
    })
}
fn address(listen: Listen) -> String {
    format!("{}:{}", if listen.ipv6 { "[::1]" } else { "127.0.0.1" }, listen.port)
}
/// A `vm apply --start` that is not finished, or `null`. One whose version has
/// answered is over; the next command removes its record.
fn replacement(service: Service<'_>) -> Value {
    let told = || {
        let Some(record) = service.read::<Replacement>(Record::Replacement)? else { return Ok(Value::Null) };
        let active = service.is_being_replaced()?;
        if !active && service.unsettled()?.is_none() {
            return Ok(Value::Null);
        }
        let previous = wake::previous(service, &record)?;
        Result::Ok(json!({"active": active, "wasStopped": record.was_stopped, "previousImageId": previous.image_id}))
    };
    told().unwrap_or_else(|failure| json!({"error": failure.message}))
}
/// How the last wake ended; `null` when it was never tried.
fn last_result(service: Service<'_>, port: u16, detailed: bool) -> Value {
    let outcome = match service.read::<Outcome>(Record::Outcome) {
        Ok(None) => return Value::Null,
        Ok(Some(outcome)) => outcome,
        Err(failure) => return json!({"error": failure.message}),
    };
    let mut last = json!({
        "result": outcome.result,
        "reason": outcome.reason.as_deref().unwrap_or("none"),
        "timeMs": outcome.time_ms,
        "message": sentence(&outcome, Some(port).filter(|_| !is_defined_after(service, outcome.time_ms))),
        "exitCode": outcome.exit_code,
        "signal": outcome.signal,
        "outOfMemory": outcome.out_of_memory,
        "listeningPorts": outcome.listening_ports.as_deref().unwrap_or_default(),
        "failures": outcome.failures,
        "lastFailureMs": outcome.last_failure_ms.filter(|_| outcome.failures > 0),
    });
    if detailed {
        last["detail"] = outcome.message.unwrap_or_default().into();
        last["refusal"] = outcome.refusal.unwrap_or_default();
    }
    last
}
/// The result does not say of which definition it is. After a `vm apply` the port
/// of the present one need not be the port that was waited for.
fn is_defined_after(service: Service<'_>, time_ms: i64) -> bool {
    let written = service.dir().join("config.yaml").symlink_metadata().and_then(|file| file.modified());
    let since_1970 = written.ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok());
    since_1970.is_some_and(|at| at.as_millis() as i64 > time_ms)
}
/// `say_result` of host/service/observe.c for a container. `port`: `None` when it
/// is not known any more.
fn sentence(outcome: &Outcome, port: Option<u16>) -> String {
    let ready = outcome.result == "ready";
    let port = port.map_or_else(|| "its port".into(), |port| format!("port {port}"));
    let mut text = match outcome.reason.as_deref() {
        None if ready => format!("answered on {port}"),
        Some("lock") => "another command held the service for too long".into(),
        Some("prepare") => "what it needs could not be prepared".into(),
        Some("admission") if outcome.result == "refused" => "this computer had no room for it".into(),
        Some("admission") => "it could not be decided whether this computer has room for it".into(),
        Some("backoff") => format!("not tried again yet after {} failures in a row", outcome.failures),
        Some("vm") => "its container did not start or went off by itself".into(),
        Some("guest") => "the connection to its container failed".into(),
        // A wrong port is the most common mistake, so the open ones are named.
        Some("notReady") => {
            let ports: Vec<_> = outcome.listening_ports.iter().flatten().map(u16::to_string).collect();
            let found = match ports.len() {
                0 => "nothing answered there".into(),
                1 => format!("{} is open", ports[0]),
                _ => format!("{} are open", ports.join(", ")),
            };
            format!("waited for {port}, but {found}")
        }
        Some("exited") => "the service ended by itself".into(),
        _ => "ended without a reason".into(),
    };
    text += &switch::how_it_ended(outcome);
    if let Some(detail) = outcome.message.as_deref().filter(|detail| !ready && !detail.is_empty()) {
        text += &format!(": {detail}");
    }
    text
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        super::{
            address::Opener,
            fake_engine::FakeEngine,
            relay::{Counts, Target},
            store::TestHome,
            systemd::tests::Fake,
        },
        *,
    };
    use std::collections::BTreeSet;

    fn of(fake: &Fake) -> (Context, Openers) {
        let store = fake.home.store.clone();
        let mesh = super::super::mesh::Mesh::Sockets(store.clone());
        let openers = Openers { instead: Some(Opener::Systemd(fake.manager.clone())) };
        (Context { store, engines: Engines::default(), mesh, name: "web".into(), making: Default::default() }, openers)
    }

    /// Requirements 13.22 and 14.4: asleep only when a connection wakes it.
    #[tokio::test]
    async fn the_state_is_that_of_the_address_and_of_the_run() {
        let fake = Fake::new("states", TestHome::CONFIG);
        let (context, openers) = of(&fake);
        let state = async || {
            let row = status(&context, &openers, None).await.unwrap();
            (row["state"].as_str().unwrap().to_owned(), row["reason"].as_str().unwrap_or_default().to_owned())
        };
        // Never started: nobody is asked.
        fake.open().await.unwrap();
        assert_eq!(state().await, ("stopped".into(), String::new()));
        fake.web().update_holdings(|holdings| holdings.opener = Some(Kind::Systemd)).unwrap();
        assert_eq!(state().await, ("asleep".into(), String::new()));
        fake.set(|state| state.run = "deactivating");
        let (word, reason) = state().await;
        assert!(word == "unknown" && reason.contains("begins or ends"), "{word} {reason}");
        fake.set(|state| (state.run, state.socket) = ("inactive", "failed"));
        let (word, reason) = state().await;
        assert!(word == "closed" && reason.ends_with("vm start opens it again"), "{word} {reason}");
        fake.manager.close(fake.web()).await.unwrap();
        assert_eq!(state().await, ("stopped".into(), String::new()));
    }


    /// `vm apply` writes another config.yaml at any moment.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_status_is_of_one_version() {
        let fake = Fake::new("mixed", TestHome::CONFIG);
        let (context, openers) = of(&fake);
        let store = fake.home.store.clone();
        let is_over = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let over = is_over.clone();
        let writer = std::thread::spawn(move || {
            let web = store.service("web").unwrap();
            for mib in (128..1024).cycle() {
                if over.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                let port = 10_000 + mib;
                let text = TestHome::CONFIG.replace("memoryMiB: 128", &format!("memoryMiB: {mib}"));
                web.set_config(&text.replace(":18080", &format!(":{port}"))).unwrap();
            }
        });
        let mut mixed = Vec::new();
        for _ in 0..300 {
            let row = status(&context, &openers, None).await.unwrap();
            // One is of the definition, the other of what is made of it.
            let port = row["address"].as_str().unwrap().rsplit_once(':').unwrap().1.parse::<u64>().unwrap();
            if port != 18080 && port != 10_000 + row["memoryMiB"].as_u64().unwrap() {
                mixed.push((port, row["memoryMiB"].clone()));
            }
        }
        is_over.store(true, std::sync::atomic::Ordering::Relaxed);
        writer.join().unwrap();
        assert!(mixed.is_empty(), "{mixed:?}");
    }

    #[tokio::test]
    async fn a_status_has_the_settings_and_the_last_result_but_no_secret() {
        let config = TestHome::CONFIG
            .replace("reference: nginx", "build: {context: /srv, dockerfile: /srv/D, args: {MODE: hunter2}}")
            .replace("  rootDisk", "  secrets: {KEY: hunter3}\n  rootDisk")
            .replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]\nenv: {LEVEL: hunter4}\natLogin: true\n\
                command: [hunter5]\nargs: [hunter6]");
        let fake = Fake::new("row", &config);
        let (context, openers) = of(&fake);
        let web = fake.web();
        let row = status(&context, &openers, None).await.unwrap();
        for (member, value) in [
            ("kind", json!("Service")),
            ("name", json!("web")),
            ("directory", json!(web.dir())),
            ("address", json!("127.0.0.1:18080")),
            ("protocol", json!("http")),
            ("port", json!(80)),
            ("cpus", json!(1)),
            ("memoryMiB", json!(128)),
            ("rootGiB", json!(1)),
            ("idleSeconds", json!(60)),
            ("atLogin", json!(true)),
            ("data", Value::Null),
            ("connects", json!([])),
            ("definitionVersion", json!(web.version().unwrap())),
            ("lastResult", Value::Null),
            ("lastOperation", Value::Null),
        ] {
            assert_eq!(row.get(member), Some(&value), "{member}");
        }
        assert_eq!(row["image"]["build"], json!({"context": "/srv", "dockerfile": "/srv/D"}));
        assert_eq!(row["image"]["id"].as_str().map(str::len), Some(71));
        let definition = &row["definition"];
        assert_eq!(definition["image"]["build"]["args"], json!(["MODE"]));
        assert_eq!((&definition["env"], &definition["secretEnv"]), (&json!(["LEVEL"]), &json!(["KEY"])));
        assert_eq!(row["usedBy"], json!([]));

        // The record of a replacement has a whole config.yaml.
        let previous = Replacement { schema_version: 1, previous_config: config.clone(), was_stopped: true };
        web.write(Record::Replacement, &previous).unwrap();
        let replaced = status(&context, &openers, None).await.unwrap();
        assert_eq!(replaced["replacement"], json!({
            "active": false, "wasStopped": true, "previousImageId": row["image"]["id"],
        }));
        let rows = list(&context.store, &context.engines, &openers).await.unwrap();
        for told in [&row, &replaced, &rows] {
            assert!(!told.to_string().contains("hunter"), "{told}");
        }
        web.forget_replacement().unwrap();

        let failed = Outcome {
            schema_version: 1,
            result: "failed".into(),
            reason: Some("exited".into()),
            time_ms: 5,
            message: Some("why".into()),
            exit_code: Some(3),
            failures: 1,
            last_failure_ms: Some(5),
            token: Some("hunter9".into()),
            ..Outcome::default()
        };
        web.write(Record::Outcome, &failed).unwrap();
        web.update_operation(|now| (now.operation, now.status) = ("vm stop".into(), "completed".into())).unwrap();
        let started = Started {
            launched: true,
            address: None,
            targets: vec![("db".into(), "failed", Some("why".into()))],
            warnings: vec!["w".into()],
        };
        let row = status(&context, &openers, Some(&started)).await.unwrap();
        let last = json!({
            "result": "failed", "reason": "exited", "timeMs": 5, "exitCode": 3, "signal": null,
            "message": "the service ended by itself, with exit code 3: why", "detail": "why",
            "outOfMemory": null, "listeningPorts": [], "refusal": null, "failures": 1, "lastFailureMs": 5,
        });
        assert_eq!(row["lastResult"], last);
        assert_eq!(row["lastOperation"]["operation"], "vm stop");
        assert_eq!(row["startedTargets"], json!([{"name": "db", "result": "failed", "message": "why"}]));
        let alone = Started { targets: Vec::new(), ..started };
        let row = status(&context, &openers, Some(&alone)).await.unwrap();
        assert!(row.get("startedTargets").is_none(), "{row}");
        assert_eq!(row["warnings"], json!(["w"]));
    }

    /// Row 16-03. The services are those of `service-views` in hamn-dev, which
    /// compares the same file with macOS.
    #[tokio::test]
    async fn same_members_as_macos() {
        let web = TestHome::CONFIG.replace("cpus: 1", "cpus: 1\nconnects: [db]\ndata: {mountPoint: /data, sizeGiB: 1}");
        let secrets = "secrets: {KEY: a}\n  rootDisk";
        let web = web.replace("cpus: 1", "cpus: 1\nenv: {MODE: a}\nargs: [a]\nsecretEnv: [KEY]").replace("rootDisk", secrets);
        let build = "build: {context: /srv, dockerfile: /srv/D, args: {MODE: a}}";
        let fake = Fake::new("members", &web.replace("reference: nginx", build));
        let (context, openers) = of(&fake);
        fake.home.add("db", TestHome::CONFIG);
        let (service, db) = (fake.web(), fake.home.store.service("db").unwrap());
        service.write(Record::Replacement, &Replacement {
            schema_version: 1,
            previous_config: web,
            was_stopped: false,
        }).unwrap();
        let refused = Outcome {
            result: "refused".into(),
            reason: Some("admission".into()),
            refusal: Some(json!({"admission": "refused"})),
            ..Outcome::default()
        };
        service.write(Record::Outcome, &refused).unwrap();
        db.write(Record::Outcome, &Outcome { result: "failed".into(), ..Outcome::default() }).unwrap();
        switch::note(service, "vm start", "launching").unwrap();
        switch::ended::<()>(service, &Err(Failure::new("operationFailed", "why")));
        service
            .update_holdings(|holdings| {
                holdings.opener = Some(Kind::Systemd);
                holdings.not_applied = vec![("rootGiB".into(), None)];
            })
            .unwrap();
        fake.open().await.unwrap();
        fake.set(|state| state.run = "active");
        let target = Target { name: "db".into(), ..Target::default() };
        let counts = Counts { open: 1, from: vec![("db".into(), 1)], targets: vec![target], last_activity_ms: 5 };
        let _run = fake.reports(Report { state: "running".into(), counts: Some(counts), ..Report::default() });

        let mut told: Vec<(&str, BTreeSet<String>)> = vec![("list", BTreeSet::new()), ("status", BTreeSet::new())];
        for row in list(&context.store, &context.engines, &openers).await.unwrap().as_array().unwrap() {
            members(row, "", &mut told[0].1);
        }
        for name in ["db", "web"] {
            let context = Context { name: name.into(), ..context.clone() };
            members(&status(&context, &openers, None).await.unwrap(), "", &mut told[1].1);
        }
        let reference = include_str!("../../tests/host/service_view_members.txt");
        let (list, status) = reference.split_once("[vm status]\n").unwrap();
        let lines = |text: &str| -> BTreeSet<String> {
            text.lines().filter(|line| !line.starts_with(['#', '['])).map(str::to_owned).collect()
        };
        let more = ["engine", "engine.place", "engine.sameKernel", "notApplied", "notApplied[].applied",
            "notApplied[].setting", "left", "left.containers", "openedBy", "reason", "rootDiskLostMs", "wake.error",
            "wake.lastCheckedMs", "wake.reason"];
        // The record of a command names its process on macOS.
        let fewer = ["executableUuid", "operationId", "pid", "startSec", "startUsec"];
        let mut expected = [("list", lines(list)), ("status", lines(status))];
        for (_, members) in &mut expected {
            members.extend(more.map(str::to_owned));
        }
        for member in fewer {
            assert!(expected[1].1.remove(&format!("lastOperation.{member}")), "{member}");
        }
        expected[1].1.extend(["lastOperation.timeMs", "targets[].waitingConnections", "warnings"].map(str::to_owned));
        assert_eq!(told, expected);
    }
    fn members(value: &Value, path: &str, found: &mut BTreeSet<String>) {
        match value {
            Value::Object(object) => {
                for (name, value) in object {
                    let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
                    members(value, &path, found);
                    found.insert(path);
                }
            }
            Value::Array(entries) => entries.iter().for_each(|entry| members(entry, &format!("{path}[]"), found)),
            _ => {}
        }
    }

    /// Row 16-04, and what else only an engine has.
    #[tokio::test]
    async fn not_applied() {
        let config = TestHome::CONFIG.replace("cpus: 1", "cpus: 8\ndata: {mountPoint: /data, sizeGiB: 2}");
        let fake = Fake::new("limits", &config);
        let (context, openers) = of(&fake);
        let boot = clock::boot().unwrap();
        fake.web()
            .update_holdings(|holdings| {
                holdings.not_applied = vec![("rootGiB".into(), None), ("cpus".into(), Some("4".into()))];
                holdings.root_disk_lost_ms = Some(7);
                holdings.shared_kernel = Some(boot);
            })
            .unwrap();
        let row = status(&context, &openers, None).await.unwrap();
        let rows = list(&context.store, &context.engines, &openers).await.unwrap();
        for row in [&row, &rows[0]] {
            let settings = json!([{"setting": "rootGiB", "applied": null}, {"setting": "cpus", "applied": "4"}]);
            assert_eq!((&row["notApplied"], &row["cpus"]), (&settings, &json!(8)));
            assert_eq!(row["rootDiskLostMs"], 7);
            assert_eq!(row["engine"], json!({"place": "unix:///no/such/docker.sock", "sameKernel": true}));
            // What a person gives to docker volume.
            assert_eq!(row["data"]["path"], format!("hamn.{}.web.data", context.store.home));
        }
        // Seen before this computer was started again.
        fake.web().update_holdings(|holdings| holdings.shared_kernel = Some("another".into())).unwrap();
        assert!(status(&context, &openers, None).await.unwrap()["engine"]["sameKernel"].is_null());
    }

    /// Rows 18-11 and 5.7: nothing begins, and nothing is written.
    #[tokio::test]
    async fn asks_nothing_when_asleep() {
        let fake = Fake::new("quiet", TestHome::CONFIG);
        let engine = FakeEngine::start().await;
        let (context, openers) = of(&fake);
        let context = Context { engines: engine.engines(), ..context };
        fake.home.add("db", TestHome::CONFIG);
        fake.web().update_holdings(|holdings| holdings.opener = Some(Kind::Systemd)).unwrap();
        fake.open().await.unwrap();
        fake.done();
        let files = || {
            let (mut files, mut folders) = (Vec::new(), vec![fake.home.path.clone()]);
            while let Some(folder) = folders.pop() {
                for entry in std::fs::read_dir(folder).unwrap() {
                    let entry = entry.unwrap();
                    let known = entry.metadata().unwrap();
                    if known.is_dir() {
                        folders.push(entry.path());
                    }
                    files.push((entry.path(), known.len(), known.modified().unwrap()));
                }
            }
            files.sort();
            files
        };
        let before = files();
        let rows = list(&context.store, &context.engines, &openers).await.unwrap();
        assert_eq!((&rows[0]["state"], &rows[1]["state"]), (&json!("stopped"), &json!("asleep")));
        assert_eq!(status(&context, &openers, None).await.unwrap()["state"], "asleep");
        assert_eq!(files(), before);
        assert_eq!(fake.done(), Vec::<String>::new());
        let changes: Vec<_> = engine.requests().into_iter().filter(|request| !request.starts_with("GET ")).collect();
        assert_eq!(changes, Vec::<String>::new());
    }

    #[tokio::test]
    async fn wake_says_what_a_connection_would_meet_now() {
        let refusal = json!({"reasons": ["memory"], "measured": {"runningMemoryMiB": 5, "totalMemoryMiB": 9}});
        let fake = Fake::new("wake", TestHome::CONFIG);
        let (context, openers) = of(&fake);
        let web = fake.web();
        let of_last = Outcome { judged_ms: Some(7), ..Outcome::default() };
        web.write(Record::Outcome, &of_last).unwrap();
        for (outlook, expected) in [
            (
                Some(Ok(Ok(admission::Memory { total_mib: Some(9), running_mib: Some(5) }))),
                json!({"admitted": true, "reasons": [], "runningMemoryMiB": 5, "totalMemoryMiB": 9}),
            ),
            (
                Some(Ok(Err(refusal))),
                json!({"admitted": false, "reasons": ["memory"], "runningMemoryMiB": 5, "totalMemoryMiB": 9}),
            ),
            (
                Some(Err("why".into())),
                json!({
                    "admitted": null, "reasons": [], "runningMemoryMiB": null, "totalMemoryMiB": null,
                    "error": "notChecked", "reason": "why", "lastCheckedMs": 7,
                }),
            ),
        ] {
            assert_eq!(wake(web, outlook.as_ref()), expected);
        }
        assert!(wake(web, None)["reason"].as_str().unwrap().contains("in time"));

        let row = async || status(&context, &openers, None).await.unwrap();
        let limits = json!({
            "memoryReserveMiB": 0, "memoryPressure": "critical", "maxLoadPerCpu": null, "minBatteryPercent": 0,
        });
        assert_eq!(row().await["limits"], limits);
        let wrong = std::collections::BTreeMap::from([("HAMN_ADMISSION_MEMORY_RESERVE_MIB", "much")]);
        web.write(Record::Admission, &wrong).unwrap();
        let told = row().await;
        assert!(told["wake"]["error"].is_string() && told["wake"]["admitted"].is_null(), "{told}");
        assert!(told["limits"].is_null());
        // One that is on is asked for nothing.
        web.update_holdings(|holdings| holdings.opener = Some(Kind::Systemd)).unwrap();
        fake.open().await.unwrap();
        fake.set(|state| state.run = "active");
        let _run = fake.answers("running", String::new());
        assert!(row().await["wake"].is_null());
    }

    #[tokio::test]
    async fn the_connections_are_told_by_name() {
        let fake = Fake::new("counts", &TestHome::CONFIG.replace("cpus: 1", "cpus: 1\nconnects: [db, gone, torn]"));
        let (context, openers) = of(&fake);
        fake.home.add("db", TestHome::CONFIG);
        fake.home.add("torn", "x");
        let web = fake.web();
        let targets = async || status(&context, &openers, None).await.unwrap()["targets"].clone();
        let of = |name: &str, state: &str, address: Option<&str>| {
            json!({
                "name": name, "state": state, "address": address, "openConnections": null, "waitingConnections": null,
                "totalConnections": null, "failedConnections": null, "lastActivityMs": null, "lastFailure": null,
            })
        };
        let db = of("db", "stopped", Some("127.0.0.1:18080"));
        assert_eq!(targets().await, json!([db, of("gone", "missing", None), of("torn", "unknown", None)]));

        web.update_holdings(|holdings| holdings.opener = Some(Kind::Systemd)).unwrap();
        fake.open().await.unwrap();
        fake.set(|state| state.run = "active");
        let target = Target {
            name: "db".into(),
            open: 1,
            waiting: 2,
            total: 5,
            failed: 3,
            last_activity_ms: Some(6),
            last_failure: Some("refused".into()),
        };
        let counts = Counts { open: 4, from: vec![("api".into(), 2)], targets: vec![target], last_activity_ms: 0 };
        let report = Report { state: "running".into(), ready_since_ms: Some(8), counts: Some(counts), ..Report::default() };
        let _run = fake.reports(report);
        let row = status(&context, &openers, None).await.unwrap();
        assert_eq!((&row["state"], &row["openConnections"], &row["readySinceMs"]), (&json!("running"), &json!(4), &json!(8)));
        // 0 is no time.
        assert!(row["lastActivityMs"].is_null() && row["reason"].is_null());
        assert_eq!(row["from"], json!([{"name": "api", "openConnections": 2}]));
        assert_eq!(row["targets"][0], json!({
            "name": "db", "state": "stopped", "address": "127.0.0.1:18080", "openConnections": 1, "waitingConnections": 2,
            "totalConnections": 5, "failedConnections": 3, "lastActivityMs": 6, "lastFailure": "refused",
        }));
        // The one that cannot be read may use it.
        assert!(row["usedBy"].is_null());
        fake.home.store.service("torn").unwrap().set_deleted(true).unwrap();
        let db = Context { name: "db".into(), ..context.clone() };
        assert_eq!(status(&db, &openers, None).await.unwrap()["usedBy"], json!(["web"]));
    }

    /// Requirement 12.19. A damaged record is no reason to say nothing else.
    #[tokio::test]
    async fn a_replacement_is_told_until_its_version_has_answered() {
        let fake = Fake::new("replacing", TestHome::CONFIG);
        let (context, openers) = of(&fake);
        let web = fake.web();
        let told = async || status(&context, &openers, None).await.unwrap()["replacement"].clone();
        assert!(told().await.is_null());
        let previous = TestHome::CONFIG.replace("00112233", "aabbccdd");
        let record = Replacement { schema_version: 1, previous_config: previous, was_stopped: false };
        web.write(Record::Replacement, &record).unwrap();
        let running = web.store.try_lock(super::super::store::LockName::Replacing("web".into())).unwrap().unwrap();
        let now = told().await;
        assert_eq!((&now["active"], &now["wasStopped"]), (&json!(true), &json!(false)));
        assert!(now["previousImageId"].as_str().unwrap().starts_with("sha256:aabbccdd"));
        web.note_answer(&web.version().unwrap().unwrap()).unwrap();
        assert_eq!(told().await["active"], true, "it still works");
        drop(running);
        assert!(told().await.is_null());
        web.note_answer("another version").unwrap();
        assert_eq!(told().await["active"], false);
        web.write(Record::Replacement, &json!({"hunter2": 1})).unwrap();
        let damaged = told().await;
        assert!(damaged["error"].is_string() && !damaged.to_string().contains("hunter2"), "{damaged}");
    }

    /// The sentences of `say_result`, with a container in place of the VM.
    #[test]
    fn a_result_older_than_the_definition_is_told_without_a_port() {
        let home = TestHome::new("v-port");
        home.add("web", TestHome::CONFIG);
        let web = home.store.service("web").unwrap();
        let now = crate::service::clock::wall_ms();
        for (time_ms, port) in [(now + 60_000, "port 80"), (now - 60_000, "its port")] {
            for (result, reason, expected) in [
                ("ready", None, format!("answered on {port}")),
                ("failed", Some("notReady"), format!("waited for {port}, but 3000 is open")),
            ] {
                let outcome = Outcome {
                    schema_version: 1,
                    result: result.into(),
                    reason: reason.map(str::to_owned),
                    time_ms,
                    listening_ports: Some(vec![3000]),
                    ..Outcome::default()
                };
                web.write(Record::Outcome, &outcome).unwrap();
                assert_eq!(last_result(web, 80, false)["message"], expected);
            }
        }
    }
    #[test]
    fn the_last_result_is_a_sentence() {
        let outcome = |result: &str, reason: Option<&str>| Outcome {
            result: result.into(),
            reason: reason.map(str::to_owned),
            failures: 3,
            message: Some("why".into()),
            ..Outcome::default()
        };
        for (result, reason, expected) in [
            ("ready", None, "answered on port 80"),
            ("failed", None, "ended without a reason: why"),
            ("failed", Some("lock"), "another command held the service for too long: why"),
            ("failed", Some("prepare"), "what it needs could not be prepared: why"),
            ("refused", Some("admission"), "this computer had no room for it: why"),
            ("failed", Some("admission"), "it could not be decided whether this computer has room for it: why"),
            ("failed", Some("backoff"), "not tried again yet after 3 failures in a row: why"),
            ("failed", Some("vm"), "its container did not start or went off by itself: why"),
            ("failed", Some("guest"), "the connection to its container failed: why"),
            ("failed", Some("notReady"), "waited for port 80, but nothing answered there: why"),
            ("failed", Some("exited"), "the service ended by itself: why"),
        ] {
            assert_eq!(sentence(&outcome(result, reason), Some(80)), expected);
        }
        let ports = |ports: &[u16]| Outcome { listening_ports: Some(ports.into()), ..outcome("failed", Some("notReady")) };
        assert_eq!(sentence(&ports(&[3000]), Some(80)), "waited for port 80, but 3000 is open: why");
        assert_eq!(sentence(&ports(&[3000, 9000]), Some(80)), "waited for port 80, but 3000, 9000 are open: why");
        // Requirement 6.4: the engine tells the code. A signal is a guess, and
        // what it does not say of the memory proves nothing.
        let lack = "while it ran, a process in its container was ended for lack of memory";
        for (code, signal, out_of_memory, expected) in [
            (3, None, None, "with exit code 3".to_owned()),
            (143, Some(15), None, "with exit code 143 (perhaps by signal 15)".into()),
            (137, Some(9), None, "with exit code 137 (ended by force, perhaps for lack of memory)".into()),
            (137, Some(9), Some(true), format!("with exit code 137 (ended by force, perhaps for lack of memory); {lack}")),
            (3, None, Some(true), format!("with exit code 3; {lack}")),
        ] {
            let exited = Outcome {
                exit_code: Some(code),
                signal,
                out_of_memory,
                message: None,
                ..outcome("failed", Some("exited"))
            };
            assert_eq!(sentence(&exited, Some(80)), format!("the service ended by itself, {expected}"));
        }
    }

    /// `vm stop` answers with the status, so damage is told in it.
    #[tokio::test]
    async fn what_cannot_be_read_is_told_and_is_no_failure() {
        let fake = Fake::new("damaged", TestHome::CONFIG);
        let (context, openers) = of(&fake);
        let damage = |file: &str| crate::private_files::replace(&fake.web().dir().join(file), b"{").unwrap();
        damage("service-result.json");
        damage("operation.json");
        let row = status(&context, &openers, None).await.unwrap();
        assert!(row["lastResult"]["error"].is_string() && row["recordError"].is_null() && row["state"] == "stopped");
        damage("service-engine.json");
        let row = status(&context, &openers, None).await.unwrap();
        assert!(row["recordError"].as_str().is_some_and(|text| text.contains("service-engine.json")), "{row}");
        assert_eq!(row["state"], "stopped");
        damage("config.yaml");
        let row = status(&context, &openers, None).await.unwrap();
        assert!(row["configurationError"].is_string() && row["state"] == "unknown", "{row}");
        fake.web().set_deleted(true).unwrap();
        assert_eq!(status(&context, &openers, None).await.unwrap_err().code, "notFound");
    }

    #[tokio::test]
    async fn the_list_has_all_that_are_registered_and_closes_what_is_not() {
        let fake = Fake::new("rows", TestHome::CONFIG);
        let (context, openers) = of(&fake);
        fake.open().await.unwrap();
        fake.home.add("broken", "x");
        fake.home.add("gone", TestHome::CONFIG);
        fake.home.store.service("gone").unwrap().set_deleted(true).unwrap();
        let rows = list(&context.store, &context.engines, &openers).await.unwrap();
        let names: Vec<&str> = rows.as_array().unwrap().iter().map(|row| row["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["broken", "web"]);
        assert!(rows[0]["configurationError"].is_string() && rows[1]["configurationError"].is_null());
        assert_eq!(fake.files().len(), 3);

        std::fs::remove_dir_all(fake.web().dir()).unwrap();
        let rows = list(&context.store, &context.engines, &openers).await.unwrap();
        assert_eq!(rows.as_array().map(Vec::len), Some(1));
        assert!(fake.files().is_empty() && !fake.is_open());
    }
}
