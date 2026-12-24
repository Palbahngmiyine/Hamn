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
    spec::Spec,
    store::{LockName, Outcome, Record, Service, Start},
    wake::{self, Context},
};
use crate::{
    model::{Failure, Result},
    private_files::Lock,
};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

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
/// whose outcome is waited for. After a failure or a cancel an address that
/// this call opened is closed again, one that was open stays; targets stay.
pub async fn bring_up(
    context: &Context,
    openers: &Openers,
    purpose: Purpose,
    settings: &Settings,
    cancel: &CancellationToken,
) -> Result<Started> {
    let service = context.service();
    allowed(service, purpose)?;
    let targets = open_targets(context, openers, settings, cancel).await;
    let lifecycle =
        context.store.lock(LockName::Lifecycle(context.name.clone()), Duration::from_secs(120), cancel).await?;
    // From here on nothing of this service starts, ends or is replaced. All
    // that was read before can be of another version.
    allowed(service, purpose)?;
    let spec = service.spec()?.ok_or_else(|| missing(&context.name))?;
    let mut started = Started {
        launched: false,
        address: spec.listen.map(|listen| address(&listen)),
        warnings: warnings(context, &spec, &targets),
        targets,
    };
    let recorded = service.holdings()?.and_then(|holdings| holdings.opener);
    let mut was_open = false;
    for opener in openers.of(service, &context.store) {
        match opener.seen(service, &spec).await? {
            Seen::Open(Run::On(run)) if run.state == "running" && run.version.as_ref() == Some(&spec.version) => {
                return Ok(started);
            }
            seen => was_open |= matches!(seen, Seen::Open(_)),
        }
    }
    let opener = openers.choose(&context.store, recorded).await?;
    // Only one of the same kind keeps the queue of its address.
    was_open &= recorded == Some(opener.kind());
    let (token, operation) = (token(), if purpose == Purpose::Start { "vm start" } else { "vm apply" });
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
        let outcome = answered(service, &opener, &spec, &token, started.targets.len(), cancel).await?;
        if outcome.result == "ready" { Ok(()) } else { Err(refused(service, &outcome)) }
    }
    .await;
    let released = release(context, &opener, &spec, &token, result.is_ok() || was_open).await;
    if !result.as_ref().is_err_and(|failure| failure.code == "stopped") {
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
/// `Set::targets`, those that others need first. Each under its own lifecycle
/// lock: an open one is `unchanged`, a closed one is opened and not woken.
async fn open_targets(
    _context: &Context,
    _openers: &Openers,
    _settings: &Settings,
    _cancel: &CancellationToken,
) -> Vec<(String, &'static str, Option<String>)> {
    todo!()
}
/// The outcome with `token`, looked for every 100 ms. Ends as well when none
/// will come: service-start.json is gone (a stop) or has another token, the
/// address is closed or lost, or, from 5 s after `wake` and twice seen 1 s
/// apart, `Run::Asleep`. `Changing` is waited for: an engine that is gone makes
/// the end of the run before this one take 23 s. At most 60 s and 120 s for
/// this service and each target; `cancelled` at once.
async fn answered(
    _service: Service<'_>,
    _opener: &Opener,
    _spec: &Spec,
    _token: &str,
    _targets: usize,
    _cancel: &CancellationToken,
) -> Result<Outcome> {
    todo!()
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
/// wish. Needs no readable definition. When the engine records cannot be read
/// or used, it fails, but only after the address is closed.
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
    wake::clean(context, GRACE, Duration::from_secs(40), Probes::Remove).await?;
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
fn address(_listen: &super::policy::Listen) -> String {
    todo!()
}
/// More memory than this computer has, together with its targets (requirement
/// 11.15), and linger (requirements 14.6, 14.9).
fn warnings(_context: &Context, _spec: &Spec, _targets: &[(String, &'static str, Option<String>)]) -> Vec<String> {
    todo!()
}
/// `admissionRefused` or `operationFailed` with the details of macOS and the
/// last lines of `output::tail`, read here because a way back would add its own.
fn refused(_service: Service<'_>, _outcome: &Outcome) -> Failure {
    todo!()
}
fn token() -> String {
    todo!()
}
