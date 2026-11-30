//! Linux backend: containers on the host kernel, no Hamn VM (Requirement 4).
//! T1 placeholder: every operation the policy admits fails with
//! `notImplemented` until T2 implements `vm list` and the Docker endpoint.

use crate::model::{Failure, Request, Result};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

fn not_implemented(operation: &str) -> Failure {
    Failure::new(
        "notImplemented",
        format!("{operation} is not implemented on {} yet", super::CURRENT.name()),
    )
}

pub(super) async fn call(request: &Request) -> Result<Value> {
    Err(not_implemented(&request.operation()))
}

pub(super) async fn call_control(
    request: &Request,
    _cancel: &CancellationToken,
    _events: Option<&crate::stream::Events>,
) -> Result<Value> {
    Err(not_implemented(&request.operation()))
}

pub(super) async fn docker_endpoint(request: &Request) -> Result<String> {
    Err(not_implemented(&request.operation()))
}

pub(super) fn version() -> &'static str {
    env!("HAMN_VERSION_STR")
}
