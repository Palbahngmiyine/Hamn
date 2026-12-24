//! Questions that only a program inside the engine can answer: one helper that
//! prints lines and ends. Its containers have fixed names, one set for each
//! service: whoever calls holds the lifecycle lock. Removes them in every case;
//! after a drop the next `quiet` with `Probes::Remove` does.
use super::{
    engine::{Described, Engine, Network},
    policy::addresses::Subnet,
    store::{Passed, Service},
};
use crate::model::Result;

/// Which kernel the engine runs on: this computer's while `shared_kernel` holds,
/// else asked with `machine` and recorded.
pub async fn kernel(_engine: &Engine, _service: Service<'_>, _helper: &str) -> Result<Kernel> {
    todo!()
}
/// The engine of a service, and what has to be known to use it.
pub struct Site {
    pub engine: Engine,
    pub described: Described,
    /// ID of the helper image.
    pub helper: String,
    pub kernel: Kernel,
}
pub struct Kernel {
    pub boot_id: String,
    /// /proc/meminfo of this computer is that of the engine.
    pub here: bool,
}
/// Every route and address of the engine's computer, all tables, from a helper
/// in its network (`hamn-helper routes`, new). `Err` refuses a new network.
pub async fn routes(_engine: &Engine, _service: Service<'_>, _helper: &str) -> Result<Vec<Subnet>> {
    todo!()
}
/// Whether a container reaches a program on 127.0.0.1 of this computer (old
/// rootless engines); for the answer of a registration only.
pub async fn reaches_loopback(_engine: &Engine, _service: Service<'_>, _helper: &str) -> Result<bool> {
    todo!()
}
pub struct Machine {
    pub boot_id: String,
    pub available_bytes: u64,
}
/// Within 10 s.
pub async fn machine(_engine: &Engine, _service: Service<'_>, _helper: &str) -> Result<Machine> {
    todo!()
}
/// What `Passed` would have to say now, without a helper.
pub async fn conditions(
    _engine: &Engine,
    _described: &Described,
    _network: &Network,
    _boot_id: &str,
) -> Result<Passed> {
    todo!()
}
/// Whether another bridge is kept out of `network`: `Ok(())` only for a seen
/// timeout with a living receiver. `isolationMissing` when the connection
/// came, `isolationUnknown` for everything else. Within 30 s.
pub async fn isolation(_engine: &Engine, _service: Service<'_>, _helper: &str, _network: &Network) -> Result<()> {
    todo!()
}
