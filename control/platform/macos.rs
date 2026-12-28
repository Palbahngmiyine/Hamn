//! macOS backend: the C virtualization core and profile Docker sockets.
//! Only this file and `core.rs` declare symbols of the core that acts on the
//! Mac. `service/policy` declares the pure policy code of services.

use crate::{
    core,
    model::{Failure, Request, Result, is_service, no_docker},
    service_image,
};
use serde_json::{Value, json};
use std::ffi::CString;
use std::os::unix::{ffi::OsStrExt, fs::{FileTypeExt, MetadataExt}};
use tokio_util::sync::CancellationToken;

unsafe extern "C" {
    fn hamn_core_main(argc: libc::c_int, argv: *mut *mut libc::c_char) -> libc::c_int;
}

pub(super) async fn call(request: &Request) -> Result<Value> {
    // Only a dry run comes here; the change is a managed operation.
    if request.operation() == "vm apply" {
        return service_image::plan(request).await;
    }
    let mut result = core::call(request).await?;
    if request.operation() == "vm access" {
        let rows = result.as_array_mut()
            .ok_or_else(|| Failure::new("coreProtocol", "expected profile list"))?;
        rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        // A stale socket alone does not identify a running VM. Never fall
        // back to the caller's Docker context or DOCKER_HOST.
        for row in rows {
            row["resources"] = Value::Null;
            // C lists no service here; one would have no socket to ask.
            if is_service(row) || row["state"] != "running" || row["dockerStatus"] == "recoveryRequired"
                || row["configurationError"] == true
            {
                continue;
            }
            let socket = row["dockerSocket"].as_str()
                .ok_or_else(|| Failure::new("coreProtocol", "Docker socket missing"))?;
            // The SSH forward uses StreamLocalBindMask=0177. A link to
            // another profile's socket must not attribute its resources here.
            if !std::fs::symlink_metadata(socket).is_ok_and(|m| {
                m.file_type().is_socket() && m.uid() == unsafe { libc::geteuid() }
                    && m.mode() & 0o077 == 0
            }) {
                row["resources"] = json!({"errors":{"engine":"dockerUnavailable"}});
                continue;
            }
            let resources = crate::docker::inventory(&format!("unix://{socket}")).await;
            if resources["errors"]["engine"].is_null() {
                row["dockerStatus"] = "ready".into();
            }
            row["resources"] = resources;
        }
    }
    Ok(result)
}

pub(super) async fn call_control(
    request: &Request,
    cancel: &CancellationToken,
    events: Option<&crate::stream::Events>,
) -> Result<Value> {
    if request.operation() == "vm apply" {
        return service_image::apply(request, cancel, events).await;
    }
    core::call_control(request, cancel, events).await
}

pub(super) fn is_service_profile(profile: &str) -> bool {
    core::is_service_profile(profile)
}

/// The profile VM's forwarded Docker socket, from `vm status`.
pub(super) async fn docker_endpoint(request: &Request) -> Result<String> {
    let mut status_request = request.clone();
    status_request.words = vec!["vm".into(), "status".into()];
    status_request.follow = false;
    status_request.watch = false;
    let status = core::call(&status_request).await?;
    if is_service(&status) {
        return Err(no_docker(request.profile.as_deref().unwrap_or_default()));
    }
    let socket = status["dockerSocket"]
        .as_str()
        .ok_or_else(|| Failure::new("coreProtocol", "Docker socket missing"))?;
    Ok(format!("unix://{socket}"))
}

pub(super) fn version() -> &'static str {
    core::version()
}

/// Runs `mode`, one of `super::INTERNAL_MODES`, and returns its exit code.
pub(super) fn internal_mode(mode: &str) -> i32 {
    if mode == "__core-worker" {
        return core::worker();
    }
    // C internal modes run before any Rust background thread is created.
    let args: Vec<CString> = std::env::args_os()
        .map(|arg| CString::new(arg.as_bytes()).expect("NUL in process argument"))
        .collect();
    let mut pointers: Vec<_> = args.iter().map(|arg| arg.as_ptr().cast_mut()).collect();
    pointers.push(std::ptr::null_mut());
    // C borrows argv for the duration of this call and never frees it.
    unsafe { hamn_core_main(args.len() as libc::c_int, pointers.as_mut_ptr()) }
}
