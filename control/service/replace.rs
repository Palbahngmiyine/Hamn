//! `vm apply --start` over a service that is there: its order of writes and the
//! way back (design 5.7, 17.8). The image and a new container are made by `apply`
//! before; on and off are `switch`'s; a record that was left is ended by
//! `Service::settle`, whoever finds it.
use super::{
    address::{Openers, Run, Seen},
    admission::{self, Settings},
    clock, objects,
    policy::Definition,
    probe::Site,
    spec,
    store::{LockName, Record, Replacement, Service},
    switch::{self, Purpose, Started},
    wake::{self, Context},
};
use crate::{
    model::{Failure, Result},
    private_files::Lock,
};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// The limits of a stop: 26 s of the machine, 20 s of `service-clean`.
const OFF: Duration = Duration::from_secs(26 + 20);
/// Of a start: 15 s for the address, 60 s until it answers.
const ON: Duration = Duration::from_secs(15 + 60);

/// The longest that nothing answers, there and back, for a warning before.
pub const AWAY_SECONDS: u64 = 2 * (OFF.as_secs() + ON.as_secs());

/// What the answer of `vm apply --start` says of the way.
pub enum Went {
    Forward(Started),
    /// `rolledBack`: false when the way back failed too; `previousRunning`; why.
    Back {
        rolled_back: bool,
        previous_running: Option<bool>,
        failure: Failure,
    },
}

/// Registration lock held by the caller. When `next` needs a new container, it
/// is in the engine already. `Err`: nothing was stopped or changed. `cancel`
/// ends the way there; the way back cannot be cancelled. `until`: the end of
/// the request. What is left must suffice for both ways, or nothing begins;
/// the caller fires `cancel` then.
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
    let stopped_ms = service.operation().stopped_ms;
    let _replacing = context
        .store
        .try_lock(LockName::Replacing(context.name.clone()))?
        .ok_or_else(|| Failure::new("conflict", "another vm apply --start replaces this service"))?;
    let (config, wanted) = (text(&next)?, spec::spec(&next)?);
    let before = admission::recorded(service)?;
    can_come_back(service)?;
    if let Err(refusal) = admission::look(&context.engines, service, site, &wanted, &settings.limits).await? {
        return Err(Failure {
            details: Some(refusal),
            ..Failure::new("admissionRefused", "the new settings do not fit beside what runs")
        });
    }
    let before = (state(context, openers).await?, before);
    let needed = OFF + ON + if before.0 == Before::Stopped { OFF } else { OFF + ON };
    let left = until.saturating_duration_since(Instant::now());
    if left < needed {
        return Err(Failure::new(
            "operationFailed",
            format!(
                "{} s of the time limit are left, and replacing service {} and going back can take {} s; nothing was stopped or changed; use a longer --timeout",
                left.as_secs(),
                context.name,
                needed.as_secs()
            ),
        ));
    }
    if cancel.is_cancelled() {
        return Err(Failure::new("cancelled", "nothing was changed"));
    }
    remember(service, before.0 == Before::Stopped)?;
    let went = async {
        let lifecycle = switch::end(context, openers, cancel).await?;
        // The version that was on can have answered until now, and is the one to
        // come back to then.
        remember(service, before.0 == Before::Stopped)?;
        service.set_config(&config)?;
        drop(lifecycle);
        switch::bring_up(context, openers, Purpose::Replace { stopped_ms }, settings, cancel).await
    }
    .await;
    let went = match went {
        Ok(started) => {
            if let Err(failure) = service.forget_replacement() {
                crate::query_process::report(failure.message);
            }
            Went::Forward(started)
        }
        Err(failure) => back(context, openers, stopped_ms, &before, failure).await,
    };
    // The container and the tag that nothing names any more. Left to the next
    // command when the engine fails here.
    if let Err(failure) = objects::sweep(&site.engine, service).await {
        crate::query_process::report(failure.message);
    }
    Ok(went)
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Before {
    Stopped,
    Asleep,
    Awake,
}
/// `Lost` counts as asleep: the user wants it open.
pub async fn state(context: &Context, openers: &Openers) -> Result<Before> {
    let service = context.service();
    let Some(spec) = service.spec()? else { return Err(switch::missing(&context.name)) };
    for opener in openers.of(service, &context.store) {
        match opener.seen(service, &spec).await? {
            Seen::Closed => {}
            Seen::Open(Run::On(run)) if !run.state.is_empty() => return Ok(Before::Awake),
            _ => return Ok(Before::Asleep),
        }
    }
    Ok(Before::Stopped)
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
    let Some(config) = left.map_or_else(|| service.config(), |config| Ok(Some(config)))? else {
        return Err(switch::missing(service.name));
    };
    let previous =
        Definition::parse_stored(wake::host(service.store), service.name, config.as_bytes()).map_err(wake::not_valid)?;
    service.store.set()?.check(&previous).map_err(|error| {
        let why = wake::not_valid(error);
        Failure { message: format!("the present version could not come back: {}", why.message), ..why }
    })
}
/// config.yaml, whole.
pub fn text(definition: &Definition) -> Result<String> {
    let text = definition.text().map_err(wake::not_valid)?;
    Ok(String::from_utf8_lossy(text.as_bytes()).into_owned())
}

/// The way back that the record describes, whatever was changed since: its
/// number names its container, and a start puts the limits right. Starts it
/// unless it was stopped or a `vm stop` came. The record stays when it fails.
async fn back(
    context: &Context,
    openers: &Openers,
    stopped_ms: Option<i64>,
    before: &(Before, Settings),
    failure: Failure,
) -> Went {
    let service = context.service();
    let never = CancellationToken::new();
    let done = async {
        let lifecycle = switch::end(context, openers, &never).await?;
        let record = service
            .read::<Replacement>(Record::Replacement)?
            .ok_or_else(|| Failure::new("recordInvalid", "the replacement record is gone"))?;
        service.set_config(&record.previous_config)?;
        service.write(Record::Admission, &before.1.texts)?;
        drop(lifecycle);
        let running = if record.was_stopped {
            Some(false)
        } else {
            match switch::bring_up(
                context,
                openers,
                if before.0 == Before::Awake { Purpose::Replace { stopped_ms } } else { Purpose::Restore { stopped_ms } },
                &before.1,
                &never,
            )
            .await
            {
                Ok(_) => Some(true),
                Err(failure) if failure.code == "stopped" => Some(false),
                Err(failure) => return Err(failure),
            }
        };
        service.forget_replacement()?;
        Ok(running)
    }
    .await;
    match done {
        Ok(previous_running) => Went::Back { rolled_back: true, previous_running, failure },
        Err(second) => Went::Back {
            rolled_back: false,
            previous_running: None,
            failure: Failure {
                code: "outcomeUnknown".into(),
                message: format!("{}; going back failed: {}", failure.message, second.message),
                ..failure
            },
        },
    }
}

#[cfg(test)]
#[path = "replace_tests.rs"]
mod tests;
