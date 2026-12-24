//! Who keeps the address of a service open while it sleeps. The commands know
//! only this file; systemd.rs and resident.rs know nothing of each other.
use super::{
    driver::Report,
    resident,
    spec::Spec,
    store::{Kind, Service, Store},
    systemd,
};
use crate::model::Result;
use std::sync::Arc;

#[derive(Clone)]
pub enum Opener {
    Systemd(systemd::Manager),
    Resident(resident::Client),
    /// The process of a test is the resident process.
    #[cfg(test)]
    Here(Arc<resident::Host>),
}
/// What is seen without a connection to the address and without waking.
pub enum Seen {
    /// Neither a unit nor an entry of the open list.
    Closed,
    Open(Run),
    /// It should be open and is not (requirements 13.22, 14.4), with the
    /// reason.
    Lost(String),
}

pub enum Run {
    /// No run, and none was asked for: a connection wakes it.
    Asleep,
    /// One ends or begins and does not answer yet: the unit is
    /// `activating` or `deactivating` or has a job; the task has not begun.
    Changing,
    On(Report),
}

/// From a kind to its opener. A test gives its own, and nothing else is
/// replaced there.
#[derive(Clone, Default)]
pub struct Openers {
    #[cfg(test)]
    pub instead: Option<Opener>,
}
impl Openers {
    /// For a start: the systemd user manager when this computer has one
    /// that answers, else the resident process; a manager that is there and does
    /// not answer: `recorded`, else the resident process. Windows: the latter.
    pub async fn choose(&self, _store: &Arc<Store>, _recorded: Option<Kind>) -> Result<Opener> {
        todo!()
    }
    /// Those that may have opened this service: the recorded one, which fails
    /// later when it cannot be reached; none when no start was ever recorded;
    /// every one that this computer has when the record cannot be read.
    pub fn of(&self, _service: Service<'_>, _store: &Arc<Store>) -> Vec<Opener> {
        todo!()
    }
}
impl Opener {
    pub fn kind(&self) -> Kind {
        todo!()
    }
    /// The address of `spec`, and no other, is open and wakes the service.
    /// Closes first what differs. On failure nothing is left behind.
    /// Lifecycle lock held. Within 15 s.
    pub async fn open(&self, _service: Service<'_>, _spec: &Spec) -> Result<()> {
        todo!()
    }
    /// Runs the service now, connection or not: ends a run that is not ready
    /// and begins one that reads service-start.json. Does not wait for it.
    pub async fn wake(&self, _service: Service<'_>) -> Result<()> {
        todo!()
    }
    /// Closed now, and no run of the service is left: one that is on is told to
    /// stop and waited for, at most 100 s. Writes nothing, so that it needs no
    /// lock; the lock may be held by the very run that this ends. An opener
    /// that cannot be reached is a failure. Idempotent. As `close`, it uses the
    /// names under `Service::recorded`, also when they are of another home.
    pub async fn halt(&self, _service: Service<'_>) -> Result<()> {
        todo!()
    }
    /// `halt`, and then nothing opens it again, no timer and no login: unit
    /// files and the entry of the open list are gone. Lifecycle lock held,
    /// since a later start writes them again. Idempotent.
    pub async fn close(&self, _service: Service<'_>) -> Result<()> {
        todo!()
    }
    /// Within 300 ms for the run, 2 s for systemd. Reads only.
    pub async fn seen(&self, _service: Service<'_>, _spec: &Spec) -> Result<Seen> {
        todo!()
    }
}
