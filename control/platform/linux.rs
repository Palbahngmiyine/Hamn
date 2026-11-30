//! Linux backend: containers on the host kernel, no Hamn VM (Requirement 4).
//!
//! Hamn owns no state here: Docker Engine and kubeconfig belong to the user.
//! The policy table admits only `vm list` among `vm …`/`system …`
//! operations, so `call` answers that one and `call_control` is never
//! reached; both still refuse anything else rather than trusting the caller.

use super::{CURRENT, policy};
use crate::model::{Failure, Request, Result};
use serde_json::{Value, json};
use std::ffi::OsStr;
use tokio_util::sync::CancellationToken;

/// Docker's own default for Unix hosts (bollard `DEFAULT_SOCKET`).
const DEFAULT_DOCKER_HOST: &str = "unix:///var/run/docker.sock";

/// The `vm list` answer: Hamn manages no environments on Linux. The host
/// Docker Engine appears in the TUI through its existing Docker context row.
pub(super) async fn call(request: &Request) -> Result<Value> {
    let operation = request.operation();
    match operation.as_str() {
        "vm list" => Ok(json!([])),
        _ => Err(not_on_linux(&operation)),
    }
}

pub(super) async fn call_control(
    request: &Request,
    _cancel: &CancellationToken,
    _events: Option<&crate::stream::Events>,
) -> Result<Value> {
    Err(not_on_linux(&request.operation()))
}

/// `DOCKER_HOST` when set and non-empty, else the default socket.
pub(super) async fn docker_endpoint(_request: &Request) -> Result<String> {
    endpoint(std::env::var_os("DOCKER_HOST").as_deref())
}

/// Pure endpoint decision from an injected `DOCKER_HOST` value. An empty
/// value means unset, as in the Docker CLI. A non-UTF-8 value is refused
/// with `invalidRequest` rather than silently replaced by the default.
fn endpoint(docker_host: Option<&OsStr>) -> Result<String> {
    match docker_host {
        None => Ok(DEFAULT_DOCKER_HOST.to_owned()),
        Some(value) if value.is_empty() => Ok(DEFAULT_DOCKER_HOST.to_owned()),
        Some(value) => value
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| Failure::new("invalidRequest", "DOCKER_HOST is not valid UTF-8")),
    }
}

fn not_on_linux(operation: &str) -> Failure {
    policy::unsupported(CURRENT, operation, "Hamn manages no VM on the Linux host")
}

pub(super) fn version() -> &'static str {
    env!("HAMN_VERSION_STR")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn linux_endpoint_prefers_docker_host() {
        let injected = OsStr::new("tcp://127.0.0.1:2375");
        assert_eq!(endpoint(Some(injected)).unwrap(), "tcp://127.0.0.1:2375");
    }

    #[test]
    fn linux_endpoint_defaults_to_var_run_socket() {
        assert_eq!(endpoint(None).unwrap(), "unix:///var/run/docker.sock");
    }

    #[test]
    fn linux_endpoint_ignores_empty_docker_host() {
        assert_eq!(
            endpoint(Some(OsStr::new(""))).unwrap(),
            "unix:///var/run/docker.sock"
        );
    }

    #[tokio::test]
    async fn linux_vm_list_is_empty() {
        let request = Request {
            words: vec!["vm".into(), "list".into()],
            ..Default::default()
        };
        assert_eq!(call(&request).await.unwrap(), serde_json::json!([]));
    }
}
