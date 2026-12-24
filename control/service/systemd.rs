//! The units of a service and the user manager that runs them (design 17.5).
use super::{
    spec::Spec,
    store::{Service, Store},
};
use crate::model::Result;
use std::{
    path::{Path, PathBuf},
    pin::Pin,
    process::Output,
    sync::Arc,
};

/// `systemctl --user` with these arguments, ended after 10 s (a stop: 100 s).
/// A test gives the answers, so that a manager can fail between two calls.
pub type Systemctl =
    Arc<dyn Fn(Vec<String>) -> Pin<Box<dyn Future<Output = std::io::Result<Output>> + Send>> + Send + Sync>;
#[derive(Clone)]
pub struct Manager {
    pub call: Systemctl,
    /// `$XDG_RUNTIME_DIR/systemd/user`, gone after a reboot.
    pub runtime: PathBuf,
    /// `~/.config/systemd/user`, for `atLogin`.
    pub config: PathBuf,
}

pub struct Unit {
    pub name: String,
    pub text: String,
}
/// Socket, service, re-open timer. Pure; the texts follow design 17.5.
/// `Err`: a path that no unit file can hold (a control character).
pub fn units(
    _service: &str,
    _home: &str,
    _spec: &Spec,
    _program: &Path,
    _user_home: &Path,
    _mesh: &Path,
) -> std::result::Result<[Unit; 3], &'static str> {
    todo!()
}
/// One word of ExecStart= or a value of Environment=: quoted, with `%`, `$`,
/// `"` and `\` escaped; `None` for a control character.
pub fn word(_text: &str, _command: bool) -> Option<String> {
    todo!()
}

impl Manager {
    /// `None`: this computer was not started with systemd. `Err`: it was, and
    /// the manager of this user does not answer or is stopping.
    pub async fn find() -> Result<Option<Self>> {
        todo!()
    }
    pub async fn open(&self, _service: Service<'_>, _spec: &Spec) -> Result<()> {
        todo!()
    }
    pub async fn wake(&self, _service: Service<'_>) -> Result<()> {
        todo!()
    }
    pub async fn halt(&self, _service: Service<'_>) -> Result<()> {
        todo!()
    }
    pub async fn close(&self, _service: Service<'_>) -> Result<()> {
        todo!()
    }
    /// For `vm list` (requirement 5.6): lists the units of this home first;
    /// closes each whose service is not there, under its lifecycle lock, which
    /// is only tried, and after its definition was looked for again. One that
    /// cannot be read is there.
    pub async fn sweep(&self, _store: &Store) -> Result<()> {
        todo!()
    }
    /// `Some`: linger, for requirements 14.6 and 14.9.
    pub async fn linger(&self) -> Option<bool> {
        todo!()
    }
}
/// `hamn service-run <name>`: exit code 10 for `End::Over` and `End::Stopped`,
/// 1 otherwise.
pub fn service_run(_name: &str) -> i32 {
    super::modes::not_yet("service-run")
}
/// `hamn service-clean <name>`, ExecStopPost: `wake::clean` within 20 s. Waits
/// for no lock, since `vm stop` holds it and waits for this; tries it once, and
/// removes probes only when it got it. 0 after a success, 1 otherwise.
pub fn service_clean(_name: &str) -> i32 {
    super::modes::not_yet("service-clean")
}
