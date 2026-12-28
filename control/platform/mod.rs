//! The platform layer (Requirement 1): the one place that knows which OS
//! runs environments. Callers outside this module never reach `core::`.
//!
//! The platform is fixed at compile time (`cfg(target_os)`); exactly one
//! backend module is compiled, and each backend has the same functions as
//! the ones below. Every VM call is first checked against the pure
//! `policy::support` table: an unsupported operation fails with
//! `unsupportedOnPlatform` and never reaches the backend.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod policy;
#[cfg(windows)]
pub mod windows;
// Pure wsl.exe output parsing, compiled and tested on every OS (T4 fills it).
pub mod wsl_parse;

#[cfg(target_os = "linux")]
use linux as backend;
#[cfg(target_os = "macos")]
use macos as backend;
#[cfg(windows)]
use windows as backend;

pub use policy::{CURRENT, Platform, Support, support, unsupported};

use crate::model::{Request, Result};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Process modes that are no operation of the CLI. On macOS all but the last
/// two run the C core (Requirement 3.4); `service::modes` has the last three on
/// the other systems.
const INTERNAL_MODES: [&str; 10] = [
    "__core-worker",
    "vmrun",
    "port-observer",
    "udp-forward",
    "mount-inotify-watch",
    "qcow2-extract",
    "workspace-reclaim",
    "service-run",
    "service-clean",
    "service-host",
];

/// `Err(unsupportedOnPlatform)` when this platform does not run the request.
/// `service` asks first, before argument validation, so a refused operation
/// reports the platform rather than an argument problem.
pub fn admit(request: &Request) -> Result<()> {
    let operation = request.operation();
    match support(CURRENT, &operation) {
        Support::Supported => Ok(()),
        Support::Unsupported { reason } => Err(policy::unsupported(CURRENT, &operation, reason)),
    }
}

/// Runs a `vm …` or `system …` request that needs no cancellation channel.
/// Same contract as the macOS `core::call`: the result value or a failure.
pub async fn call(request: &Request) -> Result<Value> {
    admit(request)?;
    backend::call(request).await
}

/// Runs a managed (mutating `vm …`, `system upgrade`) request. `cancel`
/// reaches the backend, which waits for the operation's own outcome.
pub async fn call_control(
    request: &Request,
    cancel: &CancellationToken,
    events: Option<&crate::stream::Events>,
) -> Result<Value> {
    admit(request)?;
    backend::call_control(request, cancel, events).await
}

/// The Docker Engine address for a `docker …` request without `--context`:
/// a URI that `docker::execute` accepts (`unix://…`, `npipe://…`, `tcp://…`).
pub async fn docker_endpoint(request: &Request) -> Result<String> {
    backend::docker_endpoint(request).await
}

/// Whether `vm` operations of this system can be about a service.
pub fn offers_services() -> bool {
    support(CURRENT, "vm apply") == Support::Supported
}

/// Whether `profile` is a service (kind Service) of this user among the
/// profiles of macOS, as far as its configuration can be read, or a service
/// and no distribution on Windows. On Linux there is nothing to tell apart:
/// `false`.
pub fn is_service_profile(profile: &str) -> bool {
    #[cfg(target_os = "macos")]
    return macos::is_service_profile(profile);
    #[cfg(windows)]
    return windows::is_service_profile(profile);
    #[cfg(target_os = "linux")]
    {
        let _ = profile;
        false
    }
}

/// Without a home folder, as in some containers, there can be no service, and
/// a list of them is empty rather than a failure.
#[cfg(not(target_os = "macos"))]
pub fn has_home(home: Option<&std::ffi::OsStr>) -> bool {
    home.map(std::path::Path::new).is_some_and(|home| {
        home.is_absolute() && !matches!(home.metadata(), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    })
}

/// Resolve the home for preferences and kubeconfig. Keep Unix HOME semantics.
/// On Windows an empty setting must never select the working directory.
pub fn config_home(
    windows: bool,
    var: impl Fn(&str) -> Option<std::ffi::OsString>,
) -> Option<std::ffi::OsString> {
    if !windows {
        return var("HOME");
    }
    var("HOME")
        .filter(|value| !value.is_empty())
        .or_else(|| var("USERPROFILE").filter(|value| !value.is_empty()))
}

/// Resolve the host engine for both the native CLI and the structured API.
/// No profile socket or WSL distribution can select a host engine. An invalid
/// override must not silently redirect a request to the default engine.
pub fn host_endpoint(platform: Platform, value: Option<&std::ffi::OsStr>) -> Result<String> {
    use crate::model::Failure;
    let default = match platform {
        Platform::LinuxHost => "unix:///var/run/docker.sock",
        Platform::Wsl => "npipe:////./pipe/docker_engine",
        Platform::MacVm => return Err(Failure::new("invalidRequest", "select a Docker profile or context")),
    };
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(default.into());
    };
    let endpoint = value.to_str()
        .ok_or_else(|| Failure::new("invalidRequest", "DOCKER_HOST is not valid UTF-8"))?;
    // This value appears in argv, the target header and connection errors.
    let authority = endpoint.split_once("://").map_or(endpoint, |(_, rest)| rest)
        .split('/').next().unwrap_or_default();
    if authority.contains('@') || endpoint.contains(['?', '#']) || endpoint.chars().any(char::is_control) {
        return Err(Failure::new("invalidRequest", "DOCKER_HOST must be a plain endpoint without credentials, query or fragment"));
    }
    Ok(endpoint.into())
}

/// The release version this executable was built from; never empty.
pub fn version() -> &'static str {
    backend::version()
}

/// The exit code of an internal mode named by the first argument, or `None`
/// for any other argument. One that this system does not have is refused
/// (exit 2).
pub fn internal_mode(mode: &str) -> Option<i32> {
    if !INTERNAL_MODES.contains(&mode) {
        return None;
    }
    #[cfg(target_os = "macos")]
    let done = match mode {
        "service-clean" | "service-host" => {
            Err(unsupported(CURRENT, mode, "launchd opens the addresses of services there"))
        }
        _ => Ok(macos::internal_mode(mode)),
    };
    #[cfg(not(target_os = "macos"))]
    let done = {
        use crate::service::modes;
        // The name of a service is ASCII, so nothing is lost of one.
        let arguments: Vec<_> = std::env::args_os().skip(2).map(|text| text.to_string_lossy().into_owned()).collect();
        modes::parse(CURRENT, mode, &arguments).map(modes::run)
    };
    Some(done.unwrap_or_else(|failure| {
        eprintln!("hamn: {}: {}", failure.code, failure.message);
        2
    }))
}
