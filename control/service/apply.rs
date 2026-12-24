//! `vm apply` up to the point where a service that is there has to give way: the
//! order of a registration, what is taken back when it fails, and `--dry-run`
//! (design 17.8). The rest of `--start` is `replace`.
use super::{
    address::Openers,
    policy::{Definition, change::Change},
    probe::Site,
    spec::Spec,
    store::Store,
    wake::Context,
};
use crate::{model::Result, private_files::Lock, stream::Events};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub struct Request {
    pub definition: Vec<u8>,
    /// Of the file, links resolved: what `context` is relative to.
    pub folder: std::path::PathBuf,
    pub dry_run: bool,
    pub start: bool,
    /// When the request's time is over.
    pub until: tokio::time::Instant,
}
/// The whole command. Until the service is stopped or config.yaml is written,
/// everything that was made is removed again after a failure or a cancel, but
/// not a new data volume, which the failure names.
pub async fn apply(
    _context: &Context,
    _openers: &Openers,
    _request: Request,
    _cancel: &CancellationToken,
    _events: Option<&Events>,
) -> Result<Value> {
    todo!()
}
/// The definition as it will be stored: image ID, number, secrets of this
/// environment or of the stored one.
struct Next {
    definition: Definition,
    spec: Spec,
    change: Change,
    warnings: Vec<String>,
}
/// The checks among services (requirement 1.3, design 5.6): without the lock
/// first, then again under it.
fn fits_beside(_store: &Store, _next: &Definition) -> Result<()> {
    todo!()
}
/// Makes volume, network, container and tag of `next` and records them; not
/// config.yaml. Holds the lifecycle lock for each probe, not longer: a sleeping
/// service has to wake meanwhile.
async fn make(_context: &Context, _site: &Site, _next: &mut Next, _registration: &Lock) -> Result<()> {
    todo!()
}
/// Requirement 13.17: a service that is recorded on another engine is refused,
/// with both addresses, unless that engine is reached and has neither a
/// container nor the volume of it. `Ok(())` also for one that is new or deleted.
async fn same_engine(_context: &Context, _wanted: &super::store::Place, _engine_id: &str) -> Result<()> {
    todo!()
}
