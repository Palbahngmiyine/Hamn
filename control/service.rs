/// The connection helper of service containers on Linux and Windows.
/// macOS has service VMs instead, and only runs the tests.
#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(not(test), allow(dead_code, reason = "running services in an engine comes next and is its caller"))]
mod helper_image;
#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(not(test), allow(dead_code, reason = "tools/hamn-dev and build.rs use the rest"))]
mod helper_kit;

use crate::{
    model::{Failure, Request, Result},
    platform,
};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub mod policy;

pub async fn execute_stream(
    request: &Request,
    cancel: &CancellationToken,
    events: Option<crate::stream::Events>,
) -> Result<Value> {
    if request.operation() == "capabilities" {
        return Ok(crate::capabilities::describe());
    }
    platform::admit(request)?;
    request.validate()?;
    if request.operation() == "k8s contexts list" {
        return Ok(crate::kubeconfig::contexts(&crate::kubeconfig::load(
            request,
        )?));
    }
    // Upgrade workers own a transactional shell/helper tree. Like VM workers,
    // cancellation must reach C's signal forwarding and wait for its result;
    // dropping an outer timeout would kill only the worker and orphan helpers.
    let managed = (request.words.first().is_some_and(|word| word == "vm") && request.mutates())
        || matches!(
            request.operation().as_str(),
            "system upgrade"
        );
    if cancel.is_cancelled() {
        return Err(Failure::new("cancelled", "operation cancelled"));
    }
    let run = async {
        if request.words.first().is_some_and(|word| word == "docker") {
            if request.context.is_some() {
                return crate::docker_context::execute(request, events.as_ref()).await;
            }
            let endpoint = platform::docker_endpoint(request).await?;
            crate::docker::execute(request, &endpoint, events.as_ref()).await
        } else if request.words.first().is_some_and(|word| word == "k8s") {
            crate::kubernetes::execute(request, events.as_ref()).await
        } else if managed {
            platform::call_control(request, cancel, events.as_ref()).await
        } else {
            platform::call(request).await
        }
    };
    if managed {
        return run.await;
    }
    tokio::select! {
        _ = cancel.cancelled() => Err(Failure::new(if request.mutates() {"outcomeUnknown"} else {"cancelled"}, "operation cancelled")),
        result = tokio::time::timeout(std::time::Duration::from_secs(request.timeout), run) => {
            result.map_err(|_| Failure::new(if request.mutates() {"outcomeUnknown"} else {"timeout"}, "operation deadline exceeded"))?
        }
    }
}
