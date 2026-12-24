//! Linux backend: containers on the host kernel, no Hamn VM (Requirement 4).
//!
//! Docker Engine and kubeconfig belong to the user. The `vm` operations of the
//! policy table are those of a service, which is a container here, and go to
//! `service::commands`, which refuses any other.

use super::CURRENT;
use crate::{
    model::{Request, Result},
    service::{address::Openers, commands::dispatch, engine::Engines},
    stream::Events,
};
use serde_json::Value;
use std::ffi::OsStr;
use tokio_util::sync::CancellationToken;

/// A question. The caller drops it at the end of its time.
pub(super) async fn call(request: &Request) -> Result<Value> {
    call_control(request, &CancellationToken::new(), None).await
}

pub(super) async fn call_control(
    request: &Request,
    cancel: &CancellationToken,
    events: Option<&Events>,
) -> Result<Value> {
    dispatch(&Engines::default(), &Openers::default(), request, cancel, events.cloned()).await
}

/// `DOCKER_HOST` when set and non-empty, else the default socket.
pub(super) async fn docker_endpoint(_request: &Request) -> Result<String> {
    endpoint(std::env::var_os("DOCKER_HOST").as_deref())
}

/// Pure endpoint decision from an injected `DOCKER_HOST` value. An empty
/// value means unset, as in the Docker CLI. A non-UTF-8 value is refused
/// with `invalidRequest` rather than silently replaced by the default.
fn endpoint(docker_host: Option<&OsStr>) -> Result<String> {
    super::host_endpoint(CURRENT, docker_host)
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
