//! `vm apply --start` over a service that is there: its order of writes and the
//! way back (design 5.7, 17.8). The image and a new container are made by `apply`
//! before; on and off are `switch`'s; a record that was left is ended by
//! `Service::settle`, whoever finds it.
use super::{
    address::{Openers, Run, Seen},
    admission::{self, Settings},
    apply,
    objects, output,
    policy::{Definition, change::Change, identity::Object},
    probe::Site,
    spec::{self, Spec},
    store::{LockName, Operation, Record, Replacement, Service},
    switch::{self, Purpose, Started},
    wake::{self, Context},
};
use crate::{
    model::{Failure, Result},
    private_files::Lock,
};
use serde_json::Value;
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The limits of a stop: 26 s of the machine, 20 s of `service-clean`.
const OFF: Duration = Duration::from_secs(26 + 20);
/// Of a start: 15 s for the address, 60 s until it answers.
const ON: Duration = Duration::from_secs(15 + 60);

/// The text of a failure as JSON, as on macOS (`SERVICE_FAILURE_MAX`).
const DETAILS_MAX: usize = 64 << 10;

/// The longest that nothing answers, there and back, for a warning before.
pub const AWAY_SECONDS: u64 = 2 * (OFF.as_secs() + ON.as_secs());

/// What the answer of `vm apply --start` says of the way.
pub enum Went {
    /// With the notice about the data in its warnings.
    Forward(Started),
    /// `rolledBack`: false when the way back failed too; `previousRunning`:
    /// `None` when that is not known; why, ready to be returned: its message
    /// says what became of the previous version, and its details have both.
    Back {
        rolled_back: bool,
        previous_running: Option<bool>,
        failure: Failure,
    },
}

/// Registration lock held by the caller. When `next` needs a new container, it
/// is in the engine already; `next` can be the version that is registered, see
/// `is_left`. `Err`: nothing was stopped or changed. `cancel` ends the way
/// there; the way back cannot be cancelled. `until`: the end of the request.
/// What is left must suffice for both ways, or nothing begins; the caller fires
/// `cancel` then.
///
/// A `vm stop` that comes meanwhile, or that ends meanwhile, has the last word:
/// the previous version is back then, and stopped.
#[allow(clippy::too_many_arguments)]
pub async fn replace(
    context: &Context,
    openers: &Openers,
    site: &Site,
    next: Definition,
    settings: &Settings,
    _registration: &Lock,
    until: Instant,
    cancel: &CancellationToken,
) -> Result<Went> {
    let service = context.service();
    let next = Next::new(next);
    let began = async {
        let next = next?;
        let replacing = context
            .store
            .try_lock(LockName::Replacing(context.name.clone()))?
            .ok_or_else(|| Failure::new("conflict", "another vm apply --start replaces this service"))?;
        Ok((replacing, begin(context, openers, site, &next.spec, settings, until, cancel).await?, next))
    };
    let (_replacing, mut way, next) = began.await.map_err(|failure| told(failure, "stop", None, None))?;
    let went = match way.stop(context, openers, &next, cancel).await {
        Err(failure) => Err((failure, "stop")),
        Ok(begin) => {
            let purpose = Purpose::Replace { stopped_ms: way.seen.stopped_ms };
            let started = switch::bring_up(context, openers, purpose, settings, cancel).await;
            started.map_err(|failure| {
                let output = switch::printed(service, &begin, [&way.secrets[..], &next.secrets].concat());
                let mut failure = told(failure, "start", None, None);
                if let Some(details) = &mut failure.details {
                    details["output"] = output.into();
                    details["dataDiskNotRolledBack"] = next.spec.data_mount.is_some().into();
                }
                switch::warn(&mut failure, way.data_notice(service, &next.spec, false));
                (failure, "start")
            })
        }
    };
    // Of both versions: nothing names the one that is given up any more.
    let kept = crate::build_text::patterns([&way.secrets[..], &next.secrets].concat());
    let mut went = match went {
        Ok(mut started) => {
            if let Err(failure) = service.forget_replacement() {
                switch::report(service, &switch::hidden_in(&failure.message, &kept));
            }
            started.warnings.extend(way.data_notice(service, &next.spec, true));
            Went::Forward(started)
        }
        Err((failure, stage)) => way.back(context, openers, failure, stage).await,
    };
    // The container and the tag that nothing names any more. Left to the next
    // command when the engine fails here.
    let mut left = Vec::new();
    if let Err(failure) = objects::sweep(&site.engine, service, None, &mut left).await {
        switch::report(service, &switch::hidden_in(&failure.message, &kept));
    }
    match &mut went {
        Went::Forward(started) => started.warnings.extend(left),
        Went::Back { failure, .. } => switch::warn(failure, left),
    }
    Ok(went)
}
/// For `vm apply --start` with the definition that is registered already:
/// whether an interrupted replacement has brought it, and it never answered, so
/// that `replace` with this same definition has to do the work. A record of this
/// very version names nothing else to go back to, and goes. Registration lock
/// held.
pub fn is_left(service: Service<'_>) -> Result<bool> {
    let Some(left) = service.settle()? else { return Ok(false) };
    if service.config()?.as_ref() != Some(&left.previous_config) {
        return Ok(true);
    }
    service.forget_replacement().map(|()| false)
}

/// Whether `next` is the version that a replacement record leads back to, but
/// for what no container has. It gets the number of that one then, whose
/// container is still there with its contents. Registration lock held.
pub fn takes_the_number(service: Service<'_>, next: &mut Definition) -> Result<bool> {
    let Some(number) = number_before(service, service.settle()?, next)? else { return Ok(false) };
    next.set(apply::field("stored.rootDisk"), &number).map_err(wake::not_valid).map(|()| true)
}
/// The same question for a dry run, which writes nothing.
pub fn would_take_the_number(service: Service<'_>, next: &Definition) -> Result<bool> {
    Ok(number_before(service, service.unsettled()?, next)?.is_some())
}
fn number_before(service: Service<'_>, left: Option<Replacement>, next: &Definition) -> Result<Option<String>> {
    let Some(left) = left else { return Ok(None) };
    let previous = stored(service, &left.previous_config)?;
    if matches!(apply::compare(&previous, next)?.0, Change::NewContainer | Change::Refused) {
        return Ok(None);
    }
    Ok(previous.string(apply::field("stored.rootDisk")).map(str::to_owned))
}

struct Next {
    config: String,
    spec: Spec,
    /// `spec::secrets`
    secrets: Vec<Vec<u8>>,
}
impl Next {
    fn new(definition: Definition) -> Result<Self> {
        Ok(Self { config: text(&definition)?, spec: spec::spec(&definition)?, secrets: spec::secrets(&definition) })
    }
}
/// How the service was, and also what the user wanted last, by operation.json.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Before {
    Stopped,
    /// Its address is open. Also one that is on its way up or down, and `Lost`,
    /// since the user wants it open.
    Asleep,
    Awake,
}
/// One replacement, from the moment when it may begin.
struct Way {
    /// operation.json before the state was looked at.
    seen: Operation,
    /// The state of the service then.
    now: Before,
    /// The state that the previous version gets back.
    before: Before,
    was_left: bool,
    /// Its settings, and what the present and the recorded version keep secret.
    settings: Settings,
    secrets: Vec<Vec<u8>>,
    /// The present version uses the data already.
    had_data: bool,
}
/// All that can be refused without a change.
async fn begin(
    context: &Context,
    openers: &Openers,
    site: &Site,
    next: &Spec,
    settings: &Settings,
    until: Instant,
    cancel: &CancellationToken,
) -> Result<Way> {
    let service = context.service();
    let seen = service.operation();
    let recorded = admission::recorded(service)?;
    can_come_back(service)?;
    if let Err(refusal) = admission::look(&context.engines, service, site, next, &settings.limits).await? {
        return Err(Failure {
            details: Some(refusal),
            ..Failure::new("admissionRefused", "the new settings do not fit beside what runs")
        });
    }
    let now = state(context, openers).await?;
    let left = service.settle()?;
    let before = left.as_ref().map_or(now, |left| state_recorded(left.was_stopped, wish(&seen), now));
    let needed = OFF + ON + if before == Before::Stopped { OFF } else { OFF + ON };
    let time = until.saturating_duration_since(Instant::now());
    if time < needed {
        return Err(Failure::new(
            "operationFailed",
            format!(
                "{} s of the time limit are left, and replacing service {} and going back can take {} s; nothing was stopped or changed; use a longer --timeout",
                time.as_secs(),
                context.name,
                needed.as_secs()
            ),
        ));
    }
    if cancel.is_cancelled() {
        return Err(Failure::new("cancelled", "nothing was changed"));
    }
    let present = service.definition()?.ok_or_else(|| switch::missing(service.name))?;
    let mut secrets = spec::secrets(&present);
    if let Some(left) = &left {
        secrets.extend(spec::secrets(&stored(service, &left.previous_config)?));
    }
    let had_data = spec::spec(&present)?.data_mount.is_some();
    remember(service, before == Before::Stopped)?;
    Ok(Way { seen, now, before, was_left: left.is_some(), settings: recorded, secrets, had_data })
}
impl Way {
    /// The old version off, and config.yaml that of the new one. Gives how far
    /// the log had come between the two.
    async fn stop(
        &mut self,
        context: &Context,
        openers: &Openers,
        next: &Next,
        cancel: &CancellationToken,
    ) -> Result<std::io::Result<output::Mark>> {
        let service = context.service();
        let _lifecycle = switch::end(context, openers, cancel).await?;
        // An interrupted version can have answered until now, and is the one to
        // come back to then, as it was.
        if self.was_left && service.settle()?.is_none() {
            self.before = self.now;
        }
        let is_stopped = self.obey(service);
        remember(service, self.before == Before::Stopped)?;
        if is_stopped {
            let message = format!("service {} was stopped while it was being replaced", context.name);
            return Err(Failure::new("operationFailed", message));
        }
        // Tells a later command that no `vm stop` did it.
        note(service, "stopped")?;
        service.set_config(&next.config)?;
        Ok(output::mark(&service.dir().join("logs")))
    }
    /// What the user asked for since the beginning changes `before`; `true`: a
    /// `vm stop`. A `vm start` can have been under way then. Lifecycle lock held,
    /// and before a `note` of this command.
    fn obey(&mut self, service: Service<'_>) -> bool {
        let now = service.operation();
        if now.stopped_ms != self.seen.stopped_ms {
            self.before = Before::Stopped;
            return true;
        }
        if (now.time_ms, &now.status) != (self.seen.time_ms, &self.seen.status) {
            self.before = self.before.max(wish(&now).unwrap_or(Before::Stopped));
        }
        false
    }
    /// The way back that the record describes, whatever was changed since: its
    /// number names its container, and a start puts the limits right. The record
    /// stays when it fails.
    async fn back(mut self, context: &Context, openers: &Openers, failure: Failure, stage: &str) -> Went {
        let service = context.service();
        let first = failure.message.clone();
        match self.bring_back(context, openers).await {
            Ok((previous_running, how)) => {
                let code = match failure.code.as_str() {
                    "outcomeUnknown" | "stopped" => "operationFailed",
                    code => code,
                };
                let message = format!("{first}; the previous version of service {} {how}", service.name);
                let failure = Failure { code: code.into(), message, ..failure };
                let failure = told(failure, stage, Some(true), previous_running);
                Went::Back { rolled_back: true, previous_running, failure }
            }
            Err(second) => {
                let message = format!(
                    "{first}; going back to the previous version of service {} failed: {}; vm status shows the unfinished replacement",
                    service.name, second.message
                );
                let failure = Failure { code: "outcomeUnknown".into(), message, ..failure };
                let failure = told(failure, stage, Some(false), None);
                Went::Back { rolled_back: false, previous_running: None, failure }
            }
        }
    }
    /// `previousRunning` and how it is now, for a sentence.
    async fn bring_back(&mut self, context: &Context, openers: &Openers) -> Result<(Option<bool>, &'static str)> {
        const AS_ASKED: (Option<bool>, &str) = (Some(false), "is back and stopped, as vm stop asked");
        let (service, never) = (context.service(), CancellationToken::new());
        let lifecycle = switch::end(context, openers, &never).await?;
        let mut record = service
            .read::<Replacement>(Record::Replacement)?
            .ok_or_else(|| Failure::new("recordInvalid", "the replacement record is gone"))?;
        if self.obey(service) && !record.was_stopped {
            record.was_stopped = true;
            service.write(Record::Replacement, &record)?;
        }
        service.set_config(&record.previous_config)?;
        service.write(Record::Admission, &self.settings.texts)?;
        // Only a report here: it is back without it.
        if let Err(failure) = note(service, "previous-version-restored") {
            switch::report(service, &failure.message);
        }
        drop(lifecycle);
        let stopped_ms = self.seen.stopped_ms;
        let is_stopped = || service.operation().stopped_ms != stopped_ms;
        let purpose = match self.before {
            Before::Stopped => {
                service.forget_replacement()?;
                return Ok(if is_stopped() { AS_ASKED } else { (Some(false), "is back and stopped, as it was") });
            }
            Before::Asleep => Purpose::Restore { stopped_ms },
            Before::Awake => Purpose::Replace { stopped_ms },
        };
        let how = match switch::bring_up(context, openers, purpose, &self.settings, &never).await {
            // That stop can still be under way, or have been killed: only an end of
            // its own tells that nothing runs.
            _ if is_stopped() => {
                switch::end(context, openers, &never).await?;
                AS_ASKED
            }
            Ok(_) if self.before == Before::Awake => (Some(true), "is back and answers"),
            // Nothing waited for one that never sleeps.
            Ok(started) if started.launched => {
                (None, "is back and is being started; it did not answer before either")
            }
            Ok(_) => (Some(true), "is back and waits for connections"),
            Err(failure) if failure.code == "admissionRefused" => {
                (Some(false), "is back but stopped, as this computer has no room for it now; use vm start")
            }
            Err(failure) => return Err(failure),
        };
        service.forget_replacement()?;
        Ok(how)
    }
    /// The data is not part of a replacement (requirement 12.6). That it is new
    /// is told by its registration.
    fn data_notice(&self, service: Service<'_>, next: &Spec, answered: bool) -> Option<String> {
        next.data_mount.as_ref()?;
        let volume = service.names().name(&Object::Volume);
        match (self.had_data, answered) {
            (true, true) => Some(format!(
                "the data volume is not part of a replacement: what the new version writes to {volume} stays there, also when an earlier version is applied again"
            )),
            (true, false) => Some(format!(
                "the data volume is not part of a replacement: what the new version wrote to {volume} stays there"
            )),
            (false, true) => None,
            (false, false) => Some(format!(
                "the data volume {volume} stays, with what the version that failed wrote; its size is fixed until vm delete --purge"
            )),
        }
    }
}
pub async fn state(context: &Context, openers: &Openers) -> Result<Before> {
    let service = context.service();
    let Some(spec) = service.spec()? else { return Err(switch::missing(&context.name)) };
    for opener in openers.of(service, &context.store) {
        match opener.seen(service, &spec).await? {
            Seen::Closed => {}
            Seen::Open(Run::On(run)) if run.state == "running" => return Ok(Before::Awake),
            _ => return Ok(Before::Asleep),
        }
    }
    Ok(Before::Stopped)
}
/// What the last command was for the user. `None`: another one, or a start that
/// failed. A service that others need is only opened by their start.
fn wish(last: &Operation) -> Option<Before> {
    match (last.operation.as_str(), last.status.as_str()) {
        ("vm stop" | "vm reset", _) => Some(Before::Stopped),
        ("vm start", "completed") if last.phase == "registered" => Some(Before::Asleep),
        ("vm start", "completed") => Some(Before::Awake),
        _ => None,
    }
}
/// The state that the version of a left record gets back, while the service is
/// `now` so: a replacement that was killed can have stopped it, or opened it.
fn state_recorded(was_stopped: bool, wish: Option<Before>, now: Before) -> Before {
    match wish {
        Some(Before::Stopped) if now == Before::Stopped => Before::Stopped,
        _ if !was_stopped => Before::Awake,
        None => Before::Stopped,
        _ if now == Before::Stopped => Before::Stopped,
        Some(Before::Asleep) => Before::Asleep,
        Some(_) => Before::Awake,
    }
}
/// The record before anything is stopped: the version that answered last. One
/// that was left keeps its version unless the present one has answered since.
fn remember(service: Service<'_>, was_stopped: bool) -> Result<()> {
    let previous_config = match service.settle()? {
        Some(left) => left.previous_config,
        None => service.config()?.ok_or_else(|| switch::missing(service.name))?,
    };
    service.write(Record::Replacement, &Replacement { schema_version: 1, previous_config, was_stopped })
}
/// The checks of design 5.6 for the version that `remember` would record: other
/// services can have changed since it was registered.
fn can_come_back(service: Service<'_>) -> Result<()> {
    let left = service.settle()?.map(|left| left.previous_config);
    let is_left = left.is_some();
    let Some(config) = left.map_or_else(|| service.config(), |config| Ok(Some(config)))? else {
        return Err(switch::missing(service.name));
    };
    let previous = stored(service, &config)?;
    service.store.set()?.check(&previous).map_err(|error| {
        let why = apply::conflict(error);
        if !is_left {
            return Failure { message: format!("the present version could not come back: {}", why.message), ..why };
        }
        Failure::new(
            "conflict",
            format!(
                "an earlier vm apply --start of service {0} is not finished, and the version to go back to does not fit the other services any more: {1}; nothing was stopped or changed; change them, or use vm stop, vm apply without --start and vm start, which ends the earlier replacement when the service answers",
                service.name, why.message
            ),
        )
    })
}
fn stored(service: Service<'_>, config: &str) -> Result<Definition> {
    Definition::parse_stored(wake::host(service.store), service.name, config.as_bytes()).map_err(wake::not_valid)
}
/// config.yaml, whole.
pub fn text(definition: &Definition) -> Result<String> {
    let text = definition.text().map_err(wake::not_valid)?;
    Ok(String::from_utf8_lossy(text.as_bytes()).into_owned())
}
/// A step of this command that is over.
fn note(service: Service<'_>, phase: &str) -> Result<()> {
    switch::note(service, "vm apply", phase)?;
    switch::ended(service, &Ok(()));
    Ok(())
}
/// The failure with all members that a failed `vm apply` has, beside those that
/// it had. What makes them too long is left out whole, the least useful first.
fn told(failure: Failure, stage: &str, rolled_back: Option<bool>, previous_running: Option<bool>) -> Failure {
    let mut details = switch::details(stage);
    if let (Some(all), Some(Value::Object(known))) = (details.as_object_mut(), &failure.details) {
        all.extend(known.clone());
    }
    (details["rolledBack"], details["previousRunning"]) = (rolled_back.into(), previous_running.into());
    for member in ["startedTargets", "warnings", "runningProfiles", "output"] {
        if details.to_string().len() > DETAILS_MAX
            && let Some(all) = details.as_object_mut()
        {
            all.remove(member);
        }
    }
    Failure { details: Some(details), ..failure }
}

#[cfg(test)]
#[path = "replace_tests.rs"]
mod tests;
