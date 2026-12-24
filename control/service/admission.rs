//! Whether the memory is there: what is measured, under which lock, and the
//! record that promises it. The decision itself is `policy::Limits`.
//! A refusal is the object of macOS.
use super::{
    engine::Engines,
    policy,
    probe::Site,
    spec::Spec,
    store::{Service, Store},
};
use crate::{model::Result, private_files::Lock};
use serde_json::Value;
use std::collections::BTreeMap;

/// The lock is held until this is dropped: when the engine says that the
/// container runs, or the start has failed. Dropped before `keep`, it also
/// removes the on-record: nothing was started.
pub struct Promise {
    _lock: Lock,
    record: std::path::PathBuf,
    kept: bool,
}
impl Promise {
    pub fn keep(&mut self) {
        self.kept = true
    }
}
impl Drop for Promise {
    fn drop(&mut self) {
        if !self.kept {
            let _ = crate::private_files::remove(&self.record);
        }
    }
}
/// Takes the admission lock (60 s), then measures: the engine of `site`, the
/// other recorded ones through `engines`, the kernels under them. An engine of
/// its own that does not answer, or a value that cannot be read, is an `Err`.
/// The limits are those of service-admission.json. Writes the on-record before
/// it returns `Ok(Ok(_))`.
pub async fn promise(
    _engines: &Engines,
    _service: Service<'_>,
    _site: &Site,
    _spec: &Spec,
) -> Result<std::result::Result<Promise, Value>> {
    todo!()
}
/// The same question before a replacement: `spec` with `limits`, while what
/// the service has now counts as gone (requirements 3.6, 12.21). Promises
/// nothing.
pub async fn look(
    _engines: &Engines,
    _service: Service<'_>,
    _site: &Site,
    _spec: &Spec,
    _limits: &policy::Limits,
) -> Result<std::result::Result<(), Value>> {
    todo!()
}
/// For `vm list` and `vm status`: what a wake of each would be told now, from
/// one look at the engines, within 2 s. Runs no helper and starts no
/// distribution; a service that cannot be judged without is absent.
pub async fn outlook(
    _engines: &Engines,
    _store: &Store,
    _names: &[String],
) -> BTreeMap<String, std::result::Result<(), Value>> {
    todo!()
}
/// The four `HAMN_ADMISSION_*` of this process; `invalidRequest` for one that
/// is wrong or that this system cannot measure (requirement 13.19).
pub fn settings() -> Result<Settings> {
    todo!()
}
/// Those that the service has now, for the way back of a replacement.
pub fn recorded(_service: Service<'_>) -> Result<Settings> {
    todo!()
}
#[derive(Clone)]
pub struct Settings {
    pub limits: policy::Limits,
    /// Name to value, as given; what is unset is absent.
    pub texts: BTreeMap<String, String>,
}
