//! A service on and off, as the commands do it: the order of locks, records
//! and address, for `vm start`, `vm stop`, a registration and a replacement
//! alike. What runs in the engine is `wake`'s, who opens the address
//! `address`'s.
//!
//! `cancel` is Ctrl-C and the time limit of the request, which the callers
//! keep themselves: none of this is ever dropped.
use super::{
    address::{Opener, Openers, Run, Seen},
    admission::Settings,
    objects::{GRACE, Probes},
    output,
    policy::Listen,
    spec::Spec,
    store::{LockName, Outcome, Record, Service, Start},
    wake::{self, Context},
};
use crate::{
    model::{Failure, Result},
    private_files::Lock,
};
use serde_json::json;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// A `vm start` waits so long for each service that has to wake, and once so
/// long for the end of the run before it.
const WAKE: Duration = Duration::from_secs(120);
const MARGIN: Duration = Duration::from_secs(60);
/// For a run to say what it does: as long as one takes to end, and 5 s.
const SILENT: Duration = Duration::from_secs(35);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    Start,
    /// By `replace` and its way back, which hold `Replacing`: a `vm stop` since
    /// this time (ms since 1970) wins.
    Replace {
        since_ms: i64,
    },
    /// As `Replace`, without waiting for an answer: the service was asleep.
    Restore {
        since_ms: i64,
    },
}
pub struct Started {
    pub launched: bool,
    pub address: Option<String>,
    /// name, result, message: `unchanged`, `registered`, `failed`.
    pub targets: Vec<(String, &'static str, Option<String>)>,
    pub warnings: Vec<String>,
}

/// Targets first, whose failures are only told; then the address, then one run
/// whose outcome is waited for. A run that does not say what it does is left
/// alone: a failure that changes nothing. After another failure or a cancel an
/// address that this call opened is closed again, one that was open stays;
/// targets stay.
pub async fn bring_up(
    context: &Context,
    openers: &Openers,
    purpose: Purpose,
    settings: &Settings,
    cancel: &CancellationToken,
) -> Result<Started> {
    let service = context.service();
    allowed(service, purpose)?;
    let (targets, untold) = match open_targets(context, openers, settings, cancel).await {
        Ok(targets) => (targets, None),
        Err(failure) => (
            Vec::new(),
            Some(format!("the services that {} connects to were not opened: {}", context.name, failure.message)),
        ),
    };
    let lifecycle =
        context.store.lock(LockName::Lifecycle(context.name.clone()), Duration::from_secs(120), cancel).await?;
    // From here on nothing of this service starts, ends or is replaced. All
    // that was read before can be of another version.
    allowed(service, purpose)?;
    let spec = service.spec()?.ok_or_else(|| missing(&context.name))?;
    let mut started = Started {
        launched: false,
        address: spec.listen.map(|listen| address(&listen)),
        warnings: untold.into_iter().chain(too_much_memory(context, &spec, &targets).await).collect(),
        targets,
    };
    let recorded = service.holdings()?.and_then(|holdings| holdings.opener);
    let mut was_open = false;
    for opener in openers.of(service, &context.store) {
        match seen_clearly(&opener, service, &spec, cancel).await? {
            Seen::Open(Run::On(run)) if run.state == "running" && run.version.as_ref() == Some(&spec.version) => {
                // The start that began it may be cancelled before it has seen its
                // answer. Without the record it leaves the address open.
                service.remove(Record::Start)?;
                started.warnings.extend(after_a_logout(&opener, &spec).await);
                return Ok(started);
            }
            seen => was_open |= matches!(seen, Seen::Open(_)),
        }
    }
    let opener = openers.choose(&context.store, recorded).await?;
    started.warnings.extend(after_a_logout(&opener, &spec).await);
    // Only one of the same kind keeps the queue of its address.
    was_open &= recorded == Some(opener.kind());
    let (token, operation) = (token()?, if purpose == Purpose::Start { "vm start" } else { "vm apply" });
    let result = async {
        note(service, operation, "launching")?;
        service.write(Record::Start, &Start { schema_version: 1, token: token.clone() })?;
        open_address(context, openers, &opener, &spec, settings).await?;
        note(service, operation, if matches!(purpose, Purpose::Restore { .. }) { "registered" } else { "launched" })?;
        drop(lifecycle);
        if matches!(purpose, Purpose::Restore { .. }) && spec.idle_ms > 0 {
            return Ok(());
        }
        opener.wake(service).await?;
        started.launched = true;
        let outcome = answered(service, &opener, &spec, (&token, operation), started.targets.len(), cancel).await?;
        if outcome.result == "ready" { Ok(()) } else { Err(refused(service, &spec, &outcome)) }
    }
    .await;
    let released = release(context, &opener, &spec, &token, result.is_ok() || was_open).await;
    // operation.json is about the command that stopped it then.
    if service.operation().operation == operation {
        ended(service, &result);
    }
    match (result, released) {
        (Ok(()), _) => Ok(started),
        (Err(failure), Ok(())) => Err(failure),
        // The first failure says why; that the address is open has to be added.
        (Err(failure), Err(left)) => {
            Err(Failure { message: format!("{}; {}", failure.message, left.message), ..failure })
        }
    }
}
/// What `opener` sees, but not of a run that does not say what it does: that may
/// be ready, with connections that a wake would cut. It has the time of macOS
/// for a process that neither runs nor stops. Lifecycle lock held.
async fn seen_clearly(opener: &Opener, service: Service<'_>, spec: &Spec, cancel: &CancellationToken) -> Result<Seen> {
    let begun = Instant::now();
    loop {
        match opener.seen(service, spec).await? {
            Seen::Open(Run::Silent) if begun.elapsed() < SILENT => {}
            Seen::Open(Run::Silent) => {
                return Err(Failure::new(
                    "operationFailed",
                    format!(
                        "service {} runs and does not say whether it is ready; nothing was changed; vm stop ends it",
                        service.name
                    ),
                ));
            }
            seen => return Ok(seen),
        }
        tokio::select! {
            _ = cancel.cancelled() => {
                return Err(Failure::new("cancelled", format!("the start of service {} was cancelled", service.name)));
            }
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
    }
}
/// A replacement is not interfered with, and a `vm stop` during one wins.
fn allowed(service: Service<'_>, purpose: Purpose) -> Result<()> {
    match purpose {
        Purpose::Start if service.is_being_replaced()? => {
            Err(Failure::new("conflict", "vm apply --start is replacing this service"))
        }
        Purpose::Start => Ok(()),
        Purpose::Replace { since_ms } | Purpose::Restore { since_ms } => match service.operation().stopped_ms {
            Some(at) if at >= since_ms => Err(Failure::new("stopped", "vm stop came during the replacement")),
            _ => Ok(()),
        },
    }
}
/// The address of `spec` by `opener`, and what its runs read. Lifecycle lock
/// held. What another opener has open is closed first: two would run the
/// service twice, and `vm stop` asks only the recorded one. Also for a target.
async fn open_address(
    context: &Context,
    openers: &Openers,
    opener: &Opener,
    spec: &Spec,
    settings: &Settings,
) -> Result<()> {
    let service = Service { store: &context.store, name: &spec.name };
    for other in openers.of(service, &context.store) {
        if other.kind() != opener.kind() {
            other.close(service).await?;
        }
    }
    service.write(Record::Admission, &settings.texts)?;
    service.update_holdings(|holdings| holdings.opener = Some(opener.kind()))?;
    opener.open(service, spec).await
}
/// `Set::targets`, those that others need first. `Err`: which they are cannot
/// be told; the failure of one of them is its own row.
async fn open_targets(
    context: &Context,
    openers: &Openers,
    settings: &Settings,
    cancel: &CancellationToken,
) -> Result<Vec<(String, &'static str, Option<String>)>> {
    let names = context.store.set()?.targets(&context.name).map_err(wake::not_valid)?;
    let mut targets = Vec::with_capacity(names.len());
    for name in names {
        let target = Context { name: name.clone(), making: Default::default(), ..context.clone() };
        targets.push(match open_target(&target, openers, settings, cancel).await {
            Ok(result) => (name, result, None),
            Err(failure) => (name, "failed", Some(failure.message)),
        });
    }
    Ok(targets)
}
/// Under its own lifecycle lock: an open one is `unchanged`, a closed one is
/// opened. A connection wakes it then; one that never sleeps is woken now.
async fn open_target(
    context: &Context,
    openers: &Openers,
    settings: &Settings,
    cancel: &CancellationToken,
) -> Result<&'static str> {
    let service = context.service();
    let _lifecycle = context.store.lock(LockName::Lifecycle(context.name.clone()), WAKE, cancel).await?;
    let spec = service.spec()?.ok_or_else(|| missing(&context.name))?;
    for opener in openers.of(service, &context.store) {
        if let Seen::Open(_) = opener.seen(service, &spec).await? {
            return Ok("unchanged");
        }
    }
    allowed(service, Purpose::Start)?;
    let recorded = service.holdings()?.and_then(|holdings| holdings.opener);
    let opener = openers.choose(&context.store, recorded).await?;
    open_address(context, openers, &opener, &spec, settings).await?;
    if spec.idle_ms == 0 {
        opener.wake(service).await?;
    }
    Ok("registered")
}
/// The outcome with `token`, or with that of a later `vm start` that took over,
/// looked for every 100 ms. Ends as well when none will come:
/// service-start.json is gone (a stop), the address is closed or lost, or, from
/// 5 s after `wake` and twice seen 1 s apart, `Run::Asleep`. A lost address is
/// `stopped` when operation.json no longer names `operation`. `Changing` is
/// waited for: an engine that is gone makes the end of the run before this one
/// take 23 s. At most `MARGIN`, and `WAKE` for this service and each target;
/// `cancelled` at once.
async fn answered(
    service: Service<'_>,
    opener: &Opener,
    spec: &Spec,
    (token, operation): (&str, &str),
    targets: usize,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    let (name, mut token) = (service.name, token.to_owned());
    let stopped = || Failure::new("stopped", format!("another command stopped service {name} while it started"));
    let woken = Instant::now();
    let within = MARGIN + WAKE * (1 + targets as u32);
    let (mut look, mut asleep) = (woken + Duration::from_secs(1), false);
    loop {
        // In this order: the outcome is there before anyone removes the record.
        let mut start = service.read::<Start>(Record::Start)?;
        let outcome = service.read::<Outcome>(Record::Outcome)?;
        if let Some(outcome) = outcome.filter(|outcome| outcome.token.as_ref() == Some(&token)) {
            if outcome.result != "none" {
                return Ok(outcome);
            }
            // Neither an answer nor a failure: the run was told to stop, by a
            // later `vm start` only if that has written its own record before.
            start = service.read::<Start>(Record::Start)?.filter(|start| start.token != token);
        }
        // The result of a later start is as good as an own one, as on macOS.
        token = start.ok_or_else(stopped)?.token;
        // Not each time: it can cost a process.
        if Instant::now() >= look {
            look = Instant::now() + Duration::from_secs(1);
            match opener.seen(service, spec).await? {
                Seen::Closed => {
                    return Err(Failure::new(
                        "stopped",
                        format!("the address of service {name} was closed while it started"),
                    ));
                }
                // `vm stop` closes it before it can take the record away: the run
                // that it ends has the lock.
                Seen::Lost(_) if service.operation().operation != operation => return Err(stopped()),
                Seen::Lost(reason) => {
                    return Err(Failure::new(
                        "operationFailed",
                        format!("the address of service {name} was lost while it started: {reason}"),
                    ));
                }
                Seen::Open(Run::Asleep) if woken.elapsed() >= Duration::from_secs(5) => {
                    if std::mem::replace(&mut asleep, true) {
                        return Err(Failure::new(
                            "operationFailed",
                            format!("the process of service {name} ended without a result"),
                        ));
                    }
                }
                Seen::Open(_) => asleep = false,
            }
        }
        if woken.elapsed() >= within {
            return Err(Failure::new(
                "operationFailed",
                format!("service {name} did not answer in {} s", within.as_secs()),
            ));
        }
        tokio::select! {
            _ = cancel.cancelled() => {
                return Err(Failure::new("cancelled", format!("the start of service {name} was cancelled")));
            }
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}
/// The end of a start: its record goes and, unless `keep`, its address. Cannot
/// be cancelled. Under the lifecycle lock, and only while the record is still
/// its own, because a later `vm start` may have opened the address again. The
/// lock may be held by the run that this start began; that run is ended.
async fn release(context: &Context, opener: &Opener, spec: &Spec, token: &str, keep: bool) -> Result<()> {
    let service = context.service();
    for _ in 0..60 {
        match context
            .store
            .lock(LockName::Lifecycle(context.name.clone()), Duration::from_secs(1), &CancellationToken::new())
            .await
        {
            Ok(_lifecycle) => {
                if service.read::<Start>(Record::Start)?.is_none_or(|start| start.token != token) {
                    return Ok(());
                }
                if !keep {
                    opener.close(service).await?;
                }
                return service.remove(Record::Start);
            }
            Err(failure) if failure.code != "conflict" => return Err(failure),
            // A record that stays harms nothing: the next run answers it, and an
            // answered one counts no more.
            Err(_) if keep => return Ok(()),
            Err(_) => {
                if let Seen::Open(Run::On(run)) = opener.seen(service, spec).await?
                    && run.token.as_deref() == Some(token)
                {
                    opener.halt(service).await?;
                }
            }
        }
    }
    Err(Failure::new("conflict", "another command holds the service, and its address is still open; use vm stop"))
}

/// Off: the address closed for good, no run, and the engine confirms that
/// nothing of the service runs. Returns with the lifecycle lock, so that the
/// caller changes what the next start reads before there is one. Writes no
/// wish. Needs no readable definition. When the engine or its records cannot be
/// read or used, it fails, but only after the address is closed, and says so.
pub async fn end(context: &Context, openers: &Openers, cancel: &CancellationToken) -> Result<Lock> {
    let service = context.service();
    let mut rounds = 0;
    let lifecycle = loop {
        // Again in each round: a `vm start` that had the lock opens it once more.
        for opener in openers.of(service, &context.store) {
            opener.halt(service).await?;
        }
        match context.store.lock(LockName::Lifecycle(context.name.clone()), Duration::from_secs(1), cancel).await {
            Err(failure) if failure.code == "conflict" && rounds < 180 => rounds += 1,
            lock => break lock?,
        }
    };
    for opener in openers.of(service, &context.store) {
        opener.close(service).await?;
    }
    service.remove(Record::Start)?;
    wake::clean(context, GRACE, Duration::from_secs(40), Probes::Remove).await.map_err(|failure| {
        let left = "its address is closed, and nothing confirms that its container has ended";
        Failure { message: format!("{}; {left}", failure.message), ..failure }
    })?;
    Ok(lifecycle)
}

/// operation.json: this runs now, with the names of macOS. `vm stop`,
/// `vm reset` and `vm delete` are also the wish that a replacement follows.
pub fn note(service: Service<'_>, operation: &str, phase: &str) -> Result<()> {
    service.update_operation(|record| {
        (record.schema_version, record.operation, record.phase, record.status) =
            (1, operation.into(), phase.into(), "running".into());
        if matches!(operation, "vm stop" | "vm reset" | "vm delete") {
            record.stopped_ms = Some(super::clock::wall_ms());
        }
    })
}
/// The end of it. Only a report, so a full disk does not change the answer.
pub fn ended<T>(service: Service<'_>, result: &Result<T>) {
    let status = match result {
        Ok(_) => "completed",
        Err(failure) => match failure.code.as_str() {
            "cancelled" => "cancelled",
            "outcomeUnknown" => "outcomeUnknown",
            _ => "failed",
        },
    };
    if let Err(failure) = service.update_operation(|record| record.status = status.into()) {
        eprintln!("hamn: {}", failure.message);
    }
}
pub fn missing(name: &str) -> Failure {
    Failure::new("notFound", format!("no service {name}"))
}
fn address(listen: &Listen) -> String {
    let host = if listen.ipv6 { "[::1]" } else { "127.0.0.1" };
    format!("{host}:{}", listen.port)
}
/// More memory than there is, together with its targets (requirement 11.15).
/// Asks the engine only for a service that has targets; an engine that does not
/// answer is what the start itself tells.
async fn too_much_memory(
    context: &Context,
    spec: &Spec,
    targets: &[(String, &'static str, Option<String>)],
) -> Option<String> {
    if targets.is_empty() {
        return None;
    }
    let of = |name: &String| Some(context.store.service(name).ok()?.spec().ok()??.wanted.memory_mib);
    let sum: u64 =
        targets.iter().filter_map(|(name, ..)| of(name)).chain([spec.wanted.memory_mib]).map(u64::from).sum();
    let total = wake::reach(context).await.ok()?.1.total_memory_bytes >> 20;
    (sum > total).then(|| {
        format!(
            "service {} and the services it connects to have {sum} MiB of memory together, more than the {total} MiB of this computer: they cannot all be awake at once",
            spec.name
        )
    })
}
/// What becomes of the address when the user logs out (requirements 14.6, 14.9).
pub async fn after_a_logout(opener: &Opener, spec: &Spec) -> Option<String> {
    let Opener::Systemd(manager) = opener else { return None };
    Some(if manager.linger().await? {
        format!("the address of service {} stays open after you log out, until this computer restarts", spec.name)
    } else {
        format!(
            "service {} ends when you log out; to keep it: loginctl enable-linger (this can need an administrator)",
            spec.name
        )
    })
}
/// `admissionRefused` with the refusal, else `operationFailed` with the details
/// of macOS and what the service printed last, read here because a way back
/// would add its own.
fn refused(service: Service<'_>, spec: &Spec, outcome: &Outcome) -> Failure {
    let reason = outcome.reason.as_deref();
    let why = match reason {
        Some("lock") => "another command held it for too long",
        Some("prepare") => "what it needs could not be prepared",
        Some("admission") if outcome.result == "refused" => "this computer has no room for it",
        Some("admission") => "it cannot be told whether this computer has room for it",
        Some("backoff") => "it waits after earlier failures",
        Some("vm") => "its container did not start or went off",
        Some("guest") => "the connection to its container failed",
        Some("notReady") => "its port did not open in time",
        Some("exited") => "it ended by itself",
        _ => "it did not start",
    };
    let mut message = format!("service {} did not answer: {why}", service.name);
    match (outcome.exit_code, outcome.signal) {
        (None, _) => {}
        _ if outcome.out_of_memory == Some(true) => message += " (out of memory)",
        (_, Some(signal)) => message += &format!(" (signal {signal})"),
        (Some(code), None) => message += &format!(" (exit {code})"),
    }
    if let Some(detail) = &outcome.message {
        message += &format!(": {detail}");
    }
    let listening = outcome.listening_ports.as_deref().unwrap_or_default();
    if !listening.is_empty() {
        let ports: Vec<_> = listening.iter().map(u16::to_string).collect();
        message += &format!("; open in the container: {}", ports.join(", "));
    }
    if outcome.result == "refused" {
        return Failure { details: outcome.refusal.clone(), ..Failure::new("admissionRefused", message) };
    }
    // Only these come after the start of its program; what the file has
    // otherwise was printed by an earlier run.
    let output = if matches!(reason, Some("guest" | "notReady" | "exited")) {
        output::tail(&service.dir().join("logs"), 50).unwrap_or_default().0
    } else {
        Vec::new()
    };
    let details = json!({
        "stage": "start",
        "rolledBack": null,
        "previousRunning": null,
        "output": output,
        "waitedForPort": (reason == Some("notReady")).then_some(spec.port),
        "listening": listening,
        "exitCode": outcome.exit_code.filter(|_| outcome.signal.is_none()),
        "exitSignal": outcome.signal,
        "oom": outcome.out_of_memory == Some(true),
        "dataDiskNotRolledBack": false,
    });
    Failure { details: Some(details), ..Failure::new("operationFailed", message) }
}
fn token() -> Result<String> {
    Ok(wake::random::<16>()?.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
#[path = "switch_tests.rs"]
mod tests;
