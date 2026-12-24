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
use std::{ffi::OsStr, io, path::Path};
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
    if request.operation() == "vm list" && !has_home(std::env::var_os("HOME").as_deref()) {
        return Ok(Value::Array(Vec::new()));
    }
    dispatch(&Engines::default(), &Openers::default(), request, cancel, events.cloned()).await
}

/// Without a home folder, as in some containers, there can be no service, and
/// a list of them is empty rather than a failure.
fn has_home(home: Option<&OsStr>) -> bool {
    home.map(Path::new).is_some_and(|home| {
        home.is_absolute() && !matches!(home.metadata(), Err(error) if error.kind() == io::ErrorKind::NotFound)
    })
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

    #[test]
    fn linux_without_a_home_folder_has_no_services() {
        for home in [None, Some(""), Some("home"), Some("/nonexistent/home")] {
            assert!(!has_home(home.map(OsStr::new)), "{home:?}");
        }
        assert!(has_home(Some(OsStr::new("/"))));
        // There may be services that this user cannot see: no empty list.
        assert!(has_home(Some(OsStr::new("/dev/null/home"))));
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
