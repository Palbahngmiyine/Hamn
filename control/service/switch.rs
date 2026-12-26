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
    driver::Report,
    engine::{self, CUT},
    objects::{GRACE, Probes},
    output,
    policy::{Definition, Listen},
    spec::{self, Spec},
    store::{End, LockName, Outcome, Record, Replacement, Service, Start},
    wake::{self, Context},
};
use crate::{
    build_text::{hidden, patterns},
    model::{Failure, Result},
    private_files::Lock,
};
use serde_json::{Value, json};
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
    /// By `replace` and its way back, which hold `Replacing`. A `vm stop` since
    /// they began wins; `stopped_ms` is `Operation::stopped_ms` as it was then,
    /// and any other value a later one, whatever the clock did.
    Replace {
        stopped_ms: Option<i64>,
    },
    /// As `Replace`, without waiting for an answer: the service was not up.
    Restore {
        stopped_ms: Option<i64>,
    },
}
/// name, result, message: `unchanged`, `registered` (a connection wakes it),
/// `ready`, `refused`, `failed`.
type Target = (String, &'static str, Option<String>);
pub struct Started {
    pub launched: bool,
    pub address: Option<String>,
    pub targets: Vec<Target>,
    pub warnings: Vec<String>,
}

impl Started {
    /// Adds `startedTargets` to an answer, as on macOS only when `connects` names
    /// a service.
    pub fn tell_targets(&self, answer: &mut Value) {
        let targets = self.targets.iter();
        let targets: Vec<_> =
            targets.map(|(name, result, message)| json!({"name": name, "result": result, "message": message})).collect();
        if !targets.is_empty() {
            answer["startedTargets"] = targets.into();
        }
    }
    /// A failure as macOS has it: beside its own details what became of the
    /// targets, and the warnings.
    fn beside(self, mut failure: Failure) -> Failure {
        if !self.targets.is_empty() {
            self.tell_targets(failure.details.get_or_insert_with(|| json!({})));
        }
        warn(&mut failure, self.warnings);
        failure
    }
}

/// Targets first, whose failures are only told; then the address, then one run
/// whose outcome is waited for. A run that does not say what it does is left
/// alone: a failure that changes nothing. After another failure or a cancel an
/// address that this call opened is closed again, one that was open stays;
/// targets stay, and whatever fails after them tells them.
pub async fn bring_up(
    context: &Context,
    openers: &Openers,
    purpose: Purpose,
    settings: &Settings,
    cancel: &CancellationToken,
) -> Result<Started> {
    let service = context.service();
    let last_stop = LastStop::of(service);
    allowed(service, purpose)?;
    let mut opener = who_opens(context, openers).await?;
    let (mut is_last, mut before) = (false, Vec::new());
    loop {
        let (targets, untold) = open_targets(context, openers, &opener, settings, cancel).await;
        let targets = with_earlier(std::mem::take(&mut before), targets);
        let mut started = Started { launched: false, address: None, targets, warnings: Vec::new() };
        match untold {
            Some(failure) if failure.code == "cancelled" => return Err(started.beside(failure)),
            Some(failure) => started
                .warnings
                .push(format!("the services that {} connects to were not opened: {}", context.name, failure.message)),
            None => {}
        }
        let purpose = (purpose, last_stop);
        match bring_itself_up(context, openers, &opener, is_last, purpose, settings, &mut started, cancel).await {
            Ok(true) => return Ok(started),
            // The targets have to be with the opener that it stays with.
            Ok(false) => match who_opens(context, openers).await {
                Ok(again) => (opener, before) = (again, started.targets),
                Err(failure) => return Err(started.beside(failure)),
            },
            Err(failure) => return Err(started.beside(failure)),
        }
        // Once: a client that wakes it between every look and the lock must not
        // keep this start for ever.
        is_last = true;
    }
}
/// What became of the targets in two rounds: what the first one did stays told, also
/// when the second had nothing left to do for it, or did not come to it.
fn with_earlier(earlier: Vec<Target>, mut now: Vec<Target>) -> Vec<Target> {
    for (at, first) in earlier.into_iter().enumerate() {
        match now.iter_mut().find(|(name, ..)| *name == first.0) {
            Some(again) if again.1 == "unchanged" => *again = first,
            Some(_) => {}
            None => now.insert(at.min(now.len()), first),
        }
    }
    now
}
/// `bring_up` without the targets. Adds to `started`. `false`: the other kind has
/// a run of this service now, and the service was left as it is. With `is_last`
/// that is a failure.
#[expect(clippy::too_many_arguments, reason = "all of them are what a start has")]
async fn bring_itself_up(
    context: &Context,
    openers: &Openers,
    opener: &Opener,
    is_last: bool,
    (purpose, last_stop): (Purpose, LastStop),
    settings: &Settings,
    started: &mut Started,
    cancel: &CancellationToken,
) -> Result<bool> {
    let service = context.service();
    let lifecycle =
        context.store.lock(LockName::Lifecycle(context.name.clone()), Duration::from_secs(120), cancel).await?;
    // From here on nothing of this service starts, ends or is replaced. All
    // that was read before can be of another version.
    allowed(service, purpose)?;
    let spec = service.spec()?.ok_or_else(|| missing(&context.name))?;
    started.address = spec.listen.map(|listen| address(&listen));
    started.warnings.extend(too_much_memory(context, &spec, &started.targets).await);
    // Nothing that takes long comes between the look below and the launch: who
    // connects meanwhile waits at an address that a move closes.
    let logout = after_a_logout(opener, &spec).await;
    let recorded = service.holdings()?.and_then(|holdings| holdings.opener);
    let mut was_open = false;
    for other in openers.of(service, &context.store) {
        match seen_clearly(&other, service, &spec, cancel).await? {
            // A connection woke it since the opener was chosen.
            seen if other.kind() != opener.kind() && has_a_run(&seen) => {
                if !is_last {
                    return Ok(false);
                }
                let why = format!("service {} is being started in another way; nothing of it was changed; try again", context.name);
                return Err(Failure::new("conflict", why));
            }
            // One of the other kind has begun since: its targets are not there.
            Seen::Open(Run::On(run)) if other.kind() == opener.kind() && is_done(&run, &spec) => {
                // The start that began it may be cancelled before it has seen its
                // answer. Without the record it leaves the address open.
                service.remove(Record::Start)?;
                // A replacement that ended before it stopped this version left a
                // record that no later answer would end.
                if let Err(failure) = service.note_answer(&spec.version) {
                    report(service, &failure.message);
                }
                started.warnings.extend(logout);
                started.warnings.extend(opener.remarks(service).await);
                return Ok(true);
            }
            seen => was_open |= matches!(seen, Seen::Open(_)),
        }
    }
    started.warnings.extend(logout);
    // Only one of the same kind keeps the queue of its address.
    was_open &= recorded == Some(opener.kind());
    let launch = Launch {
        operation: if purpose == Purpose::Start { "vm start" } else { "vm apply" },
        wakes: spec.idle_ms == 0 || !matches!(purpose, Purpose::Restore { .. }),
        waits: !matches!(purpose, Purpose::Restore { .. }),
        stays: was_open && !is_unanswered(service),
        others: started.targets.len(),
        last_stop,
    };
    started.launched = launch.wakes;
    launch.run(context, openers, opener, &spec, settings, lifecycle, cancel).await?;
    started.warnings.extend(opener.remarks(service).await);
    Ok(true)
}
/// What tells a `vm stop` that comes while a service starts from one before it.
/// Read before the start waits for anything: a lock that it gets can be one that
/// the stop, which goes on, still waits for. One that was killed never records
/// its end either, so an unfinished one is only named beside the failure.
#[derive(Clone, Copy)]
struct LastStop {
    time_ms: Option<i64>,
    is_over: bool,
}
impl LastStop {
    fn of(service: Service<'_>) -> Self {
        let last = service.operation();
        Self { time_ms: last.stopped_ms, is_over: !(is_a_stop(&last.operation) && last.status == "running") }
    }
    fn is_the_last(self, service: Service<'_>) -> bool {
        service.operation().stopped_ms == self.time_ms
    }
    /// The failure of a start that no later stop explains.
    fn beside(self, service: Service<'_>, failure: Failure) -> Failure {
        if self.is_over {
            return failure;
        }
        let message = format!(
            "{}; an earlier vm stop, vm reset or vm delete of service {} was still under way, or was cut off",
            failure.message, service.name
        );
        Failure { message, ..failure }
    }
}
/// `vm reset` and `vm delete` begin with one.
fn is_a_stop(operation: &str) -> bool {
    matches!(operation, "vm stop" | "vm reset" | "vm delete")
}
/// By whom a start opens the service and its targets. Neither kind reaches a
/// service of the other, so all of them have to be with one; and a service that
/// may have connections, or clients that wait for it, stays where it is. One
/// that sleeps is moved.
async fn who_opens(context: &Context, openers: &Openers) -> Result<Opener> {
    let service = context.service();
    let spec = service.spec()?.ok_or_else(|| missing(&context.name))?;
    for opener in openers.of(service, &context.store) {
        if has_a_run(&opener.seen(service, &spec).await?) {
            return Ok(opener);
        }
    }
    let recorded = service.holdings()?.and_then(|holdings| holdings.opener);
    openers.choose(&context.store, recorded).await
}
/// Of any version and in any state: who connects while one starts or stops waits
/// for the address to accept, and no report tells of it. Nobody waits while a
/// failure is held: who comes then is answered at once.
fn has_a_run(seen: &Seen) -> bool {
    matches!(seen, Seen::Open(run) if !matches!(run, Run::Asleep))
}
/// Nothing is left to do for a start.
fn is_done(run: &Report, spec: &Spec) -> bool {
    run.state == "running" && run.version.as_ref() == Some(&spec.version)
}
/// Whether the address is open only for a start that has no answer yet. Nobody
/// was told then that it is, and when this one fails too, nobody closes it later.
fn is_unanswered(service: Service<'_>) -> bool {
    let start = service.read::<Start>(Record::Start).ok().flatten().filter(|start| start.opens);
    let outcome = service.read::<Outcome>(Record::Outcome).ok().flatten().filter(|outcome| outcome.result == "ready");
    start.is_some_and(|start| outcome.is_none_or(|outcome| outcome.token != Some(start.token)))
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

/// How one service is opened, by itself or for another one.
struct Launch {
    /// For operation.json.
    operation: &'static str,
    /// One run now; otherwise a connection wakes it.
    wakes: bool,
    /// For the outcome of that run.
    waits: bool,
    /// The address, also after a failure.
    stays: bool,
    /// Services that may have to wake before it.
    others: usize,
    last_stop: LastStop,
}
impl Launch {
    /// The lifecycle lock is let go before the wait, since the run takes it.
    #[expect(clippy::too_many_arguments, reason = "all of them are what a start has")]
    async fn run(
        &self,
        context: &Context,
        openers: &Openers,
        opener: &Opener,
        spec: &Spec,
        settings: &Settings,
        lifecycle: Lock,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let (service, operation, token) = (context.service(), self.operation, token()?);
        let begin = output::mark(&service.dir().join("logs"));
        let result = async {
            note(service, operation, "launching")?;
            service.write(Record::Start, &Start { schema_version: 1, token: token.clone(), opens: self.waits && !self.stays })?;
            if !(self.wakes && self.waits) {
                // No run has this token to say that it begins without a history:
                // the first connection would wait for earlier failures.
                service.remove(Record::Outcome)?;
            }
            // The resident process ends with the last address that a stop closes.
            let or_stopped = |failure: Failure| {
                if self.last_stop.is_the_last(service) {
                    return self.last_stop.beside(service, failure);
                }
                let stopped = stopped(service.name);
                Failure { message: format!("{}: {}", stopped.message, failure.message), ..stopped }
            };
            open_address(context, openers, opener, spec, settings).await.map_err(or_stopped)?;
            note(service, operation, if self.wakes { "launched" } else { "registered" })?;
            drop(lifecycle);
            if !self.wakes {
                return Ok(());
            }
            opener.wake(service).await.map_err(or_stopped)?;
            if !self.waits {
                return Ok(());
            }
            let outcome = answered(service, opener, spec, (&token, self.last_stop), self.others, cancel).await?;
            if outcome.result == "ready" { Ok(()) } else { Err(refused(service, spec, &outcome, &begin)) }
        }
        .await;
        let released = release(context, opener, spec, &token, result.is_ok() || self.stays).await;
        // operation.json is about the command that stopped it then.
        if service.operation().operation == operation {
            ended(service, &result);
        }
        match (result, released) {
            (Ok(()), _) => Ok(()),
            (Err(failure), Ok(())) => Err(failure),
            // The first failure says why; that the address is open has to be added.
            (Err(failure), Err(left)) => {
                Err(Failure { message: format!("{}; {}", failure.message, left.message), ..failure })
            }
        }
    }
}
/// `stopped` is for `replace` and never told: macOS has no such code.
fn stopped(name: &str) -> Failure {
    Failure::new("stopped", format!("another command stopped service {name} while it started"))
}
/// A replacement is not interfered with, and a `vm stop` during one wins.
fn allowed(service: Service<'_>, purpose: Purpose) -> Result<()> {
    match purpose {
        Purpose::Start if service.is_being_replaced()? => {
            Err(Failure::new("conflict", "vm apply --start is replacing this service"))
        }
        Purpose::Start => Ok(()),
        Purpose::Replace { stopped_ms } | Purpose::Restore { stopped_ms } => {
            if service.operation().stopped_ms == stopped_ms {
                return Ok(());
            }
            Err(Failure::new("stopped", format!("service {} was stopped while it was being replaced", service.name)))
        }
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
    // What another one has open stays then.
    opener.can_open(&spec.name, spec.at_login)?;
    for other in openers.of(service, &context.store) {
        if other.kind() != opener.kind() {
            other.close(service).await?;
        }
    }
    service.write(Record::Admission, &settings.texts)?;
    service.update_holdings(|holdings| holdings.opener = Some(opener.kind()))?;
    opener.open(service, spec).await
}
/// `Set::targets`, those that others need first. A failure beside them: which
/// they are cannot be told, or `cancelled`, with a row for the one that was
/// waited for; the failure of one of them is only its own row.
async fn open_targets(
    context: &Context,
    openers: &Openers,
    opener: &Opener,
    settings: &Settings,
    cancel: &CancellationToken,
) -> (Vec<Target>, Option<Failure>) {
    let names = context.store.set().and_then(|set| set.targets(&context.name).map_err(wake::not_valid));
    let names = match names {
        Ok(names) => names,
        Err(failure) => return (Vec::new(), Some(failure)),
    };
    let mut targets = Vec::with_capacity(names.len());
    for name in names {
        let target = Context { name: name.clone(), making: Default::default(), ..context.clone() };
        targets.push(match open_target(&target, openers, opener, settings, targets.len(), cancel).await {
            Ok(result) => (name, result, None),
            Err(failure) if failure.code == "cancelled" => {
                targets.push((name, "failed", Some(failure.message.clone())));
                return (targets, Some(failure));
            }
            Err(failure) if failure.code == "admissionRefused" => (name, "refused", Some(failure.message)),
            Err(failure) => (name, "failed", Some(failure.message)),
        });
    }
    (targets, None)
}
/// Under its own lifecycle lock: an open one is `unchanged`, a closed one is
/// opened. A connection wakes it then; one that never sleeps is woken now, and
/// answers before the next one is opened. It keeps its address in any case: one
/// that never sleeps is tried again. One that the other kind has open is moved
/// to `opener`, which ends its connections.
async fn open_target(
    context: &Context,
    openers: &Openers,
    opener: &Opener,
    settings: &Settings,
    others: usize,
    cancel: &CancellationToken,
) -> Result<&'static str> {
    let service = context.service();
    let last_stop = LastStop::of(service);
    let lifecycle = context.store.lock(LockName::Lifecycle(context.name.clone()), WAKE, cancel).await?;
    let spec = service.spec()?.ok_or_else(|| missing(&context.name))?;
    for other in openers.of(service, &context.store) {
        if other.kind() == opener.kind() && matches!(other.seen(service, &spec).await?, Seen::Open(_)) {
            return Ok("unchanged");
        }
    }
    allowed(service, Purpose::Start)?;
    let launch = Launch { operation: "vm start", wakes: spec.idle_ms == 0, waits: true, stays: true, others, last_stop };
    launch.run(context, openers, opener, &spec, settings, lifecycle, cancel).await?;
    Ok(if launch.wakes { "ready" } else { "registered" })
}
/// The outcome with `token`, or with that of a later `vm start` that took over,
/// looked for every 100 ms. Ends as well when none will come:
/// service-start.json is gone (a stop), the address is closed or lost, or, from
/// 5 s after `wake` and twice seen 1 s apart, `Run::Asleep`. An address that is
/// not open any more is `stopped` when another stop than `last_stop` closed it.
/// A result that cannot be read is none, and the run writes another. `Changing` is
/// waited for: an engine that is gone makes the end of the run before this one
/// take 23 s. A look that fails says nothing: systemd can be slow. At most
/// `MARGIN`, and `WAKE` for this service and each of `others`; `cancelled` at
/// once.
async fn answered(
    service: Service<'_>,
    opener: &Opener,
    spec: &Spec,
    (token, last_stop): (&str, LastStop),
    others: usize,
    cancel: &CancellationToken,
) -> Result<Outcome> {
    let (name, mut token) = (service.name, token.to_owned());
    let woken = Instant::now();
    let within = MARGIN + WAKE * (1 + others as u32);
    let (mut look, mut asleep, mut unseen) = (woken + Duration::from_secs(1), false, None);
    loop {
        // In this order: the outcome is there before anyone removes the record.
        let start = service.read::<Start>(Record::Start)?;
        let outcome = service.read::<Outcome>(Record::Outcome).ok().flatten();
        if let Some(outcome) = outcome.filter(|outcome| outcome.token.as_ref() == Some(&token)) {
            return Ok(outcome);
        }
        // The result of a later start is as good as an own one, as on macOS.
        token = start.ok_or_else(|| stopped(name))?.token;
        // Not each time: it can cost a process.
        if Instant::now() >= look {
            look = Instant::now() + Duration::from_secs(1);
            let seen = opener.seen(service, spec).await;
            unseen = seen.as_ref().err().map(|failure| format!(": {}", failure.message));
            match seen {
                Err(_) => {}
                // `vm stop` closes it before it can take the record away: the run
                // that it ends has the lock.
                Ok(Seen::Closed | Seen::Lost(_)) if !last_stop.is_the_last(service) => return Err(stopped(name)),
                Ok(Seen::Closed) => {
                    let closed = format!("the address of service {name} was closed while it started");
                    return Err(last_stop.beside(service, Failure::new("stopped", closed)));
                }
                Ok(Seen::Lost(reason)) => {
                    let lost = format!("the address of service {name} was lost while it started: {reason}");
                    return Err(last_stop.beside(service, Failure::new("operationFailed", lost)));
                }
                Ok(Seen::Open(Run::Asleep)) if woken.elapsed() >= Duration::from_secs(5) => {
                    if std::mem::replace(&mut asleep, true) {
                        return Err(Failure::new(
                            "operationFailed",
                            format!("the process of service {name} ended without a result"),
                        ));
                    }
                }
                Ok(Seen::Open(_)) => asleep = false,
            }
        }
        if woken.elapsed() >= within {
            return Err(Failure::new(
                "operationFailed",
                format!("service {name} did not answer in {} s{}", within.as_secs(), unseen.unwrap_or_default()),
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
                if let Ok(Seen::Open(Run::On(run))) = opener.seen(service, spec).await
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
    let lifecycle = close(context, openers, cancel).await?;
    let ended = match service.lost_holdings() {
        Ok(None) => wake::clean(context, GRACE, Duration::from_secs(40), Probes::Remove).await,
        Ok(Some(lost)) | Err(lost) => Err(lost),
    };
    ended.map_err(|failure| {
        let left = "its address is closed, and nothing confirms that its container has ended";
        Failure { message: format!("{}; {left}", failure.message), ..failure }
    })?;
    Ok(lifecycle)
}
/// The part of `end` that asks no engine. When the lock is not given it fails
/// with what is so by then.
pub async fn close(context: &Context, openers: &Openers, cancel: &CancellationToken) -> Result<Lock> {
    let service = context.service();
    let mut rounds = 0;
    let lifecycle = loop {
        // Again in each round: a `vm start` that had the lock opens it once more.
        for opener in openers.of(service, &context.store) {
            opener.halt(service).await?;
        }
        match context.store.lock(LockName::Lifecycle(context.name.clone()), Duration::from_secs(1), cancel).await {
            Err(failure) if failure.code == "conflict" && rounds < 180 => rounds += 1,
            lock => {
                break lock.map_err(|failure| {
                    let left = format!(
                        "service {} may be opened again: its address is closed for now, and nothing confirms that its container has ended",
                        service.name
                    );
                    Failure { message: format!("{}; {left}", failure.message), ..failure }
                })?;
            }
        }
    };
    for opener in openers.of(service, &context.store) {
        opener.close(service).await?;
    }
    service.remove(Record::Start)?;
    Ok(lifecycle)
}

/// operation.json: this runs now, with the names of macOS. `vm stop`,
/// `vm reset` and `vm delete` are also the wish that a replacement follows.
pub fn note(service: Service<'_>, operation: &str, phase: &str) -> Result<()> {
    service.update_operation(|record| {
        (record.schema_version, record.operation, record.phase, record.status) =
            (1, operation.into(), phase.into(), "running".into());
        record.end = None;
        if is_a_stop(operation) {
            record.stopped_ms = Some(super::clock::wall_ms());
        }
    })
}
/// What went wrong, without the values of `secretEnv` (requirement 12.13): an engine
/// can repeat what it was given. It gets them only after the definition was read, so
/// a text about one that cannot be read has none.
pub fn without_secrets(service: Service<'_>, text: &str) -> String {
    hidden_in(text, &secrets_of(service))
}
/// For standard error, as `without_secrets`.
pub fn report(service: Service<'_>, text: &str) {
    crate::query_process::report(without_secrets(service, text));
}
/// What no text about this service may show: the values of its config.yaml, also of
/// one that is marked deleted, and those of the version that a replacement leads back
/// to. A command that changes or removes the two asks before and after.
pub fn secrets_of(service: Service<'_>) -> Vec<Vec<u8>> {
    let left = service.read::<Replacement>(Record::Replacement).ok().flatten().map(|left| left.previous_config);
    let texts = service.config().ok().flatten().into_iter().chain(left);
    let host = wake::host(service.store);
    let read = |text: String| Definition::parse_stored(host, service.name, text.as_bytes()).ok();
    patterns(texts.filter_map(read).flat_map(|definition| spec::secrets(&definition)).collect())
}
/// The result of a command without `secrets`, in all that is told in words. A name, a
/// state or an ID stays as it is, since a short secret can be a part of one.
pub fn cleaned(answer: Result<Value>, secrets: &[Vec<u8>]) -> Result<Value> {
    if secrets.is_empty() {
        return answer;
    }
    match answer {
        Ok(mut answer) => {
            clean(&mut answer, "", secrets);
            Ok(answer)
        }
        Err(mut failure) => {
            failure.message = hidden_in(&failure.message, secrets);
            failure.details.iter_mut().for_each(|details| clean(details, "", secrets));
            Err(failure)
        }
    }
}
/// `member`: where `value` is.
pub fn clean(value: &mut Value, member: &str, secrets: &[Vec<u8>]) {
    match value {
        Value::Object(members) => members.iter_mut().for_each(|(member, value)| clean(value, member, secrets)),
        Value::Array(values) => values.iter_mut().for_each(|value| clean(value, member, secrets)),
        Value::String(text) => {
            let is_told = match member {
                "warnings" | "message" | "detail" | "output" | "recordError" | "configurationError" => true,
                // These have a word for a program as well.
                "error" | "reason" => text.contains(' '),
                _ => false,
            };
            if is_told {
                *text = hidden_in(text, secrets);
            }
        }
        _ => {}
    }
}
/// `text` without `secrets`, also where it has words of an engine: those can end in
/// the middle of a secret, and have a blank for each control character of it.
pub fn hidden_in(text: &str, secrets: &[Vec<u8>]) -> String {
    let mut all = secrets.to_vec();
    let printable = secrets.iter().map(|secret| engine::printable(&String::from_utf8_lossy(secret)));
    all.extend(printable.filter(|secret| !secret.trim().is_empty()).map(String::into_bytes));
    let mut begun = Vec::new();
    for (end, _) in text.match_indices(CUT) {
        let before = &text.as_bytes()[..end];
        let begins = |secret: &Vec<u8>| (1..=secret.len()).rev().find(|length| before.ends_with(&secret[..*length]));
        let longest = all.iter().filter_map(|secret| Some(&secret[..begins(secret)?])).max_by_key(|part| part.len());
        begun.extend(longest.map(|part| [part, CUT.as_bytes()].concat()));
    }
    all.extend(begun);
    String::from_utf8_lossy(&hidden(text.as_bytes(), &all, usize::MAX)).into_owned()
}
/// The end of it. Only a report, so a full disk does not change the answer.
pub fn ended<T>(service: Service<'_>, result: &Result<T>) {
    let (status, exit_code) = match result.as_ref().map_err(|failure| failure.code.as_str()) {
        Ok(_) => ("completed", 0),
        Err("cancelled") => ("cancelled", 130),
        Err("outcomeUnknown") => ("outcomeUnknown", 1),
        Err(_) => ("failed", 1),
    };
    let error = result.as_ref().err().map(|failure| without_secrets(service, &failure.message)).unwrap_or_default();
    if let Err(failure) =
        service.update_operation(|record| (record.status, record.end) = (status.into(), Some(End { exit_code, error })))
    {
        report(service, &failure.message);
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
    targets: &[Target],
) -> Option<String> {
    // Only the run itself may start a distribution, after its look at the memory.
    if targets.is_empty() || wake::distribution_is_off(context).await {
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
fn refused(service: Service<'_>, spec: &Spec, outcome: &Outcome, begin: &std::io::Result<output::Mark>) -> Failure {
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
    message += &how_it_ended(outcome);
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
        // Without its definition nobody can tell what has to be hidden.
        let definition = service.definition().ok().flatten();
        definition.map(|definition| printed(service, begin, spec::secrets(&definition))).unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut details = details("start");
    details["output"] = output.into();
    details["waitedForPort"] = (reason == Some("notReady")).then_some(spec.port).into();
    details["listening"] = listening.into();
    details["exitCode"] = outcome.exit_code.into();
    details["exitSignal"] = outcome.signal.into();
    details["oom"] = outcome.out_of_memory.into();
    Failure { details: Some(details), ..Failure::new("operationFailed", message) }
}
/// To add to a sentence; nothing for a service that did not end by itself. What
/// the engine tells, and what that can mean (requirement 6.4).
pub fn how_it_ended(outcome: &Outcome) -> String {
    let Some(code) = outcome.exit_code else { return String::new() };
    let mut text = format!(", with exit code {code}");
    match outcome.signal {
        _ if code == 137 => text += " (ended by force, perhaps for lack of memory)",
        Some(signal) => text += &format!(" (perhaps by signal {signal})"),
        None => {}
    }
    if outcome.out_of_memory == Some(true) {
        text += "; while it ran, a process in its container was ended for lack of memory";
    }
    text
}
/// Since `begin`, for a result; nothing when it cannot be read.
pub fn printed(service: Service<'_>, begin: &std::io::Result<output::Mark>, secrets: Vec<Vec<u8>>) -> Vec<String> {
    let Ok(begin) = begin else { return Vec::new() };
    output::since(&service.dir().join("logs"), begin, &patterns(secrets)).unwrap_or_default()
}
/// What a failed `vm apply` says beside its message, with the members of macOS
/// (`service_failure_text`) and nothing known yet. `stage`: `definition`,
/// `build`, `convert`, `stop` or `start`.
pub fn details(stage: &str) -> Value {
    json!({
        "stage": stage,
        "rolledBack": null,
        "previousRunning": null,
        "output": [],
        "waitedForPort": null,
        "listening": [],
        "exitCode": null,
        "exitSignal": null,
        "oom": null,
        "dataDiskNotRolledBack": false,
    })
}
/// What a command has to say besides its answer goes with its failure instead,
/// where the answer has it.
pub fn warn(failure: &mut Failure, warnings: impl IntoIterator<Item = String>) {
    let mut warnings = warnings.into_iter().map(Value::from).peekable();
    if warnings.peek().is_some() {
        let details = failure.details.get_or_insert_with(|| json!({}));
        let mut told = details["warnings"].as_array().cloned().unwrap_or_default();
        told.extend(warnings);
        details["warnings"] = told.into();
    }
}
fn token() -> Result<String> {
    Ok(wake::random::<16>()?.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
#[path = "switch_tests.rs"]
mod tests;
