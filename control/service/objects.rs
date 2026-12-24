//! What a service has in the engine: volume, network, container, tag. Finds,
//! makes and removes them, and says what is wrong with one. Whether to do so,
//! and in which order with the records, is said in each function; which lock is
//! held is said there too. Reads and writes the holdings itself, by
//! `update_holdings`; what the engine cannot apply is told there as well.
//!
//! Ours is what `Home::owned` knows, by its name or by the ID in `Made`.
//! Everything looks at an object
//! before it stops or removes it: absent is asked for by name all the same,
//! since the engine may still make it; what is not ours is never touched.
use super::{
    engine::{Answer, Container, Engine},
    policy::identity::Number,
    spec::Spec,
    store::Service,
};
use crate::model::Result;
use std::time::Duration;

/// Grace of a service container at every stop.
pub const GRACE: Duration = Duration::from_secs(10);

/// For the answer of a registration (requirement 13.16).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Volume {
    /// Made now, empty.
    New,
    /// Ours by its labels, but there was no record: its contents are used.
    Adopted,
    /// The recorded one.
    Same,
}
/// The volume of the data disk, for a registration: looks by name, creates,
/// compares the label, then records value and size. `conflict`: a volume of
/// this name without our labels, with the name, and the `docker volume rm` for
/// it when it has no label at all (the engine makes such a one for a container
/// whose volume is missing).
pub async fn register_volume(_engine: &Engine, _service: Service<'_>, _size_gib: u32) -> Result<Volume> {
    todo!()
}
/// Everything `spec` needs, in the order volume, network, container; makes
/// what may be made again and records it (requirement 13.10). A definition's
/// container that is missing is recorded as lost before it is made. The only
/// place that changes the limits of a container. Refuses while a container
/// that is not ours runs with the data volume of this service, and names it.
/// Lifecycle lock held. `notFound`, and nothing else has that code: something
/// vanished between two calls, so once more from the start may do.
pub async fn ensure(_engine: &Engine, _service: Service<'_>, _helper: &str, _spec: &Spec) -> Result<Container> {
    todo!()
}
/// Makes the container `spec.number` without starting it: limits, network with
/// link-local addresses, volume, owner of the data folder; checks memory and
/// volume afterwards; records its ID. On failure removes it again.
/// Registration lock held, or the lifecycle lock (from `ensure`).
pub async fn create(_engine: &Engine, _service: Service<'_>, _helper: &str, _spec: &Spec) -> Result<Container> {
    todo!()
}
/// Who runs a probe holds the lifecycle lock, so only a caller that holds it
/// may remove them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Probes {
    Remove,
    /// They are left out of the success as well.
    Leave,
}
/// Stops the service containers and removes helpers, by name, by recorded ID
/// and by label, then lists again: success only when no container of ours runs
/// and no helper exists. Removes no service container. The caller is the only
/// one that starts this service now: it holds the lifecycle lock, or it is the
/// run itself (which gave the lock back at READY), or its `ExecStopPost`.
/// `known`: numbers that may still be made. `grace` is that of the service;
/// `within`: gives up with the last fault.
pub async fn quiet(
    _engine: &Engine,
    _service: Service<'_>,
    _known: &[Number],
    _probes: Probes,
    _grace: Duration,
    _within: Duration,
) -> Answer<Found> {
    todo!()
}
/// What `quiet` found running, so that a log can say so.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub service_ran: bool,
}
/// Removes the service containers and tags that neither the definition nor the
/// replacement record names, with the recorded anonymous volumes. Refuses
/// while one of the two cannot be read. Registration lock held.
pub async fn sweep(_engine: &Engine, _service: Service<'_>) -> Result<()> {
    todo!()
}
/// For delete: all containers, the network and the tags; keeps the volume
/// unless `purge`.
pub async fn remove_all(_engine: &Engine, _service: Service<'_>, _purge: bool) -> Result<()> {
    todo!()
}
