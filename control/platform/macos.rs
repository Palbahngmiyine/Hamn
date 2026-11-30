//! macOS backend: the C virtualization core, unchanged (Requirement 2).
//! A thin wrapper over `control/core.rs`; this file and `core.rs` hold the
//! only Rust declarations of C core symbols, so no other target links them.

use crate::{
    core,
    model::{Failure, Request, Result},
};
use serde_json::Value;
use std::{ffi::CString, os::unix::ffi::OsStrExt};
use tokio_util::sync::CancellationToken;

unsafe extern "C" {
    fn hamn_core_main(argc: libc::c_int, argv: *mut *mut libc::c_char) -> libc::c_int;
}

pub(super) async fn call(request: &Request) -> Result<Value> {
    core::call(request).await
}

pub(super) async fn call_control(
    request: &Request,
    cancel: &CancellationToken,
    events: Option<&crate::stream::Events>,
) -> Result<Value> {
    core::call_control(request, cancel, events).await
}

/// The profile VM's forwarded Docker socket, from `vm status`.
pub(super) async fn docker_endpoint(request: &Request) -> Result<String> {
    let mut status_request = request.clone();
    status_request.words = vec!["vm".into(), "status".into()];
    status_request.follow = false;
    status_request.watch = false;
    let status = core::call(&status_request).await?;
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
