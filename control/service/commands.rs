//! The `vm` commands of a service on Linux and Windows, from a request of this
//! product to the answer in the members of macOS. Runs in the process of the
//! CLI or TUI. The order of locks inside a start or an end is `switch`'s.
use super::{
    address::Openers,
    admission,
    engine::Engines,
    objects,
    policy::Host,
    store::{LockName, Record, Replacement},
    switch::{self, Purpose},
    wake::{self, Context},
};
use crate::{
    model::{Request, Result},
    stream::Events,
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The seam of `platform::call_control` and `platform::call`: one request for
/// a service, or of `vm list` and `vm schema`. They pass the default of both;
/// a test its fake engine and its own opener.
pub async fn dispatch(
    _engines: &Engines,
    _openers: &Openers,
    _request: &Request,
    _cancel: &CancellationToken,
    _events: Option<Events>,
) -> Result<Value> {
    todo!()
}

pub async fn start(context: &Context, openers: &Openers, cancel: &CancellationToken) -> Result<Value> {
    let settings = admission::settings()?;
    let started = switch::bring_up(context, openers, Purpose::Start, &settings, cancel).await;
    settled(context, cancel).await;
    super::view::status(context, openers, Some(&started?)).await
}
/// After a start, also a failed one: a replacement that was left is over when
/// its version has answered since, by this start or by a connection. The lock
/// can be another registration's for minutes; what fails is left to the next
/// command. While a `vm apply --start` runs, the record is that command's.
async fn settled(context: &Context, cancel: &CancellationToken) {
    let service = context.service();
    let work = async {
        if service.read::<Replacement>(Record::Replacement)?.is_none() || service.is_being_replaced()? {
            return Ok(());
        }
        let _registration = context.store.lock(LockName::Registration, Duration::from_secs(60), cancel).await?;
        if service.settle()?.is_none() {
            objects::sweep(&wake::reach(context).await?.0, service).await?;
        }
        Result::Ok(())
    };
    if let Err(failure) = work.await {
        eprintln!("hamn: {}", failure.message);
    }
}

/// The wish first, so that a replacement and a waiting `vm start` see it. An
/// engine that is not reached, or another one: a failure with nothing removed
/// (requirement 13.23), and the address is closed.
pub async fn stop(context: &Context, openers: &Openers, cancel: &CancellationToken) -> Result<Value> {
    let service = context.service();
    switch::note(service, "vm stop", "stopping")?;
    let off = match switch::end(context, openers, cancel).await {
        Ok(_lifecycle) => switch::note(service, "vm stop", "stopped"),
        Err(failure) => Err(failure),
    };
    switch::ended(service, &off);
    off?;
    super::view::status(context, openers, None).await
}
/// In this order: registration lock, `Service::settle` (a record that it leaves
/// is a `conflict`), the image is there, the wish, `switch::end`, a new number,
/// `objects::sweep`, a new container. The number changes before anything is
/// removed, so that no crash brings the old contents back. Stays stopped.
pub async fn reset(_context: &Context, _openers: &Openers, _cancel: &CancellationToken) -> Result<Value> {
    todo!()
}
/// Refused while another service names this one in `connects`. In this order:
/// registration lock, the wish, `switch::end`, the marker of a deleted service,
/// containers, network and tags, the records. The volume and
/// service-engine.json stay; `purge` removes them last. Repeatable.
pub async fn delete(
    _context: &Context,
    _openers: &Openers,
    _purge: bool,
    _cancel: &CancellationToken,
) -> Result<Value> {
    todo!()
}
pub fn schema(_host: Host) -> Result<Value> {
    Ok(json!({}))
}
