use crate::model::{Failure, Request, Result, is_service, no_docker};
use serde_json::{Value, json};
use std::{
    ffi::{CStr, CString},
    io::{Read, Write},
    process::Stdio,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

unsafe extern "C" {
    fn proc_cancel_install() -> i32;
    fn hamn_control_query(profile: *const libc::c_char, result: *mut *mut libc::c_char) -> i32;
    fn hamn_control_access(
        profile: *const libc::c_char,
        path: *const libc::c_char,
        result: *mut *mut libc::c_char,
    ) -> i32;
    fn hamn_control_free(result: *mut libc::c_char);
    // C borrows profile for this call and writes refusal on every return: owned
    // UTF-8 JSON on 7 (release only with hamn_control_free) and, for a
    // service, the status on 0; null otherwise.
    fn hamn_control_start(
        profile: *const libc::c_char,
        cpu: u32,
        memory: u32,
        disk: u32,
        refusal: *mut *mut libc::c_char,
    ) -> i32;
    // rosetta: 0 clears the stored setting, -1 keeps it; the core refuses 1.
    fn hamn_control_configure(
        profile: *const libc::c_char,
        cpu: u32,
        memory: u32,
        disk: u32,
        create: i32,
        rosetta: i32,
    ) -> i32;
    // C borrows profile and path for this call. On 0 it returns owned UTF-8
    // JSON through result; release only with hamn_control_free. The value
    // alone classifies a failure; a result beside one holds its details.
    fn hamn_control_apply(
        profile: *const libc::c_char,
        path: *const libc::c_char,
        dry_run: i32,
        result: *mut *mut libc::c_char,
    ) -> i32;
    fn hamn_control_stop(profile: *const libc::c_char) -> i32;
    fn hamn_control_delete(profile: *const libc::c_char) -> i32;
    // C borrows profile for this call and writes absent on every return: 1 when
    // the profile did not exist. core/control.h lists the return values.
    fn hamn_control_purge(profile: *const libc::c_char, absent: *mut i32) -> i32;
    // C borrows workspace for the call. result is written on every return:
    // owned UTF-8 JSON (release only with hamn_control_free) or null;
    // core/control.h says which JSON on which return.
    fn hamn_control_up(
        workspace: *const libc::c_char,
        cpu: u32,
        memory: u32,
        disk: u32,
        git_mount: i32,
        result: *mut *mut libc::c_char,
    ) -> i32;
    // As hamn_control_up; absent is written on every return.
    fn hamn_control_down(
        workspace: *const libc::c_char,
        purge: i32,
        absent: *mut i32,
        result: *mut *mut libc::c_char,
    ) -> i32;
    fn hamn_control_is_service(profile: *const libc::c_char) -> i32;
    // The last lines that a service printed, as owned UTF-8 JSON on 0
    // (release only with hamn_control_free). Reads files only.
    fn hamn_control_logs(
        profile: *const libc::c_char,
        lines: u32,
        result: *mut *mut libc::c_char,
    ) -> i32;
    // The schema of a service definition, owned as above. Reads nothing.
    fn hamn_control_schema(result: *mut *mut libc::c_char) -> i32;
    // Stops the VM, then deletes its disk; core/control.h describes what stays.
    fn hamn_control_reset(profile: *const libc::c_char) -> i32;
    fn hamn_control_diagnostics(
        profile: *const libc::c_char,
        path: *const libc::c_char,
        result: *mut *mut libc::c_char,
    ) -> i32;
    // C borrows the optional NUL-terminated manifest for this call. It returns
    // owned UTF-8 JSON through result; release only with hamn_control_free.
    fn hamn_control_upgrade(
        manifest: *const libc::c_char,
        check_only: i32,
        force: i32,
        result: *mut *mut libc::c_char,
    ) -> i32;
    fn hamn_control_uninstall(confirmed: i32) -> i32;
    // A static NUL-terminated ASCII string, valid for the whole process.
    fn hamn_version() -> *const libc::c_char;
    fn log_last_error() -> *const libc::c_char;
    fn cli_set_invocation_path(path: *const libc::c_char);
}

/// The build's release version, compiled into the C core. Reading it at run
/// time keeps a version-only rebuild to a relink of this crate.
pub fn version() -> &'static str {
    // SAFETY: hamn_version returns a non-null pointer to a static
    // NUL-terminated string that lives for the whole process.
    let version = unsafe { CStr::from_ptr(hamn_version()) }
        .to_str()
        .expect("the compiled Hamn version is ASCII");
    assert!(!version.is_empty(), "the compiled Hamn version is empty");
    version
}

/// Whether the configuration of `profile` says that it is a service. Reads
/// that one file; the TUI asks before it says what a change does.
pub fn is_service_profile(profile: &str) -> bool {
    // SAFETY: the name is NUL-terminated and outlives the call, which keeps
    // no state and may run in any thread (core/control.h).
    CString::new(profile).is_ok_and(|name| unsafe { hamn_control_is_service(name.as_ptr()) } == 1)
}

/// The reason the C core recorded for its latest failure in this worker,
/// empty when it recorded none. An owned copy: the buffer is C's, and the
/// next C call can clear or rewrite it.
fn recorded_error() -> String {
    // SAFETY: log_last_error returns a static NUL-terminated buffer.
    unsafe { CStr::from_ptr(log_last_error()) }
        .to_string_lossy()
        .into_owned()
}

/// `vm status` of a profile, or `vm list` without one. The C call forgets
/// the reason of an earlier call before it starts, so a recorded reason is
/// this call's. core/control.h says which it records: a profile that does
/// not exist, a configuration that cannot be read and why, or a state file
/// that cannot be read. Without one, errno says why.
fn query(profile: Option<&CString>) -> Result<Value> {
    let mut output = std::ptr::null_mut();
    let rc = unsafe {
        hamn_control_query(
            profile.map_or(std::ptr::null(), |p| p.as_ptr()),
            &mut output,
        )
    };
    query_result(rc, output)
}

/// Both query functions in core/control.h transfer a NUL-terminated JSON
/// allocation on success. Consume it here, including on a decoding error.
fn query_result(rc: i32, output: *mut libc::c_char) -> Result<Value> {
    if rc != 0 {
        // errno first: it is only meaningful right after the failed call.
        let os_error = std::io::Error::last_os_error();
        let reason = recorded_error();
        let code = if rc == 2 { "invalidRequest" } else { "profileUnavailable" };
        return Err(if reason.is_empty() {
            Failure::new(code, os_error)
        } else {
            Failure::new(code, reason)
        });
    }
    if output.is_null() {
        return Err(Failure::new("coreProtocol", "missing C result"));
    }
    let value = serde_json::from_slice(unsafe { CStr::from_ptr(output) }.to_bytes());
    unsafe { hamn_control_free(output) };
    value.map_err(|e| Failure::new("coreProtocol", e))
}

/// `vm apply`: the C core reads the definition file, compares it with the
/// stored configuration and writes. Its return value alone classifies a
/// failure. The profile's last operation record is not consulted: it belongs
/// to starts and stops and says nothing about a configuration write.
fn apply(request: &Request, profile: *const libc::c_char) -> Result<Value> {
    let file = CString::new(request.file.as_deref().unwrap_or_default())
        .map_err(|e| Failure::new("invalidRequest", e))?;
    let mut output = std::ptr::null_mut();
    // SAFETY: profile is null or a NUL-terminated string that outlives the
    // call, file is NUL-terminated, and output is a valid place for the
    // result pointer.
    let rc = unsafe {
        hamn_control_apply(
            profile,
            file.as_ptr(),
            i32::from(request.dry_run),
            &mut output,
        )
    };
    let result = if output.is_null() {
        None
    } else {
        // SAFETY: a non-null result is NUL-terminated JSON owned by this
        // call until hamn_control_free.
        let value = serde_json::from_slice(unsafe { CStr::from_ptr(output) }.to_bytes());
        unsafe { hamn_control_free(output) };
        Some(value)
    };
    if rc == 0 {
        return result
            .ok_or_else(|| Failure::new("coreProtocol", "missing C result"))?
            .map(|value| if request.dry_run { service_plan(value) } else { value })
            .map_err(|e| Failure::new("coreProtocol", e));
    }
    let message = recorded_error();
    let mut failure = Failure::new(
        apply_failure_code(rc),
        if message.is_empty() {
            "C core operation failed"
        } else {
            &message
        },
    );
    failure.details = result.and_then(std::result::Result::ok);
    Err(failure)
}

/// What a dry run of `vm apply` shows of a service: the values of
/// `image.build.args`, which can hold a credential, become their names, and
/// `warnings` says what applying the definition would lose or be refused for.
/// Any other plan stays as it is.
fn service_plan(mut plan: Value) -> Value {
    if !is_service(&plan) {
        return plan;
    }
    let mut warnings = Vec::new();
    if let Some(build) = plan.pointer_mut("/definition/image/build") {
        warnings.push("vm apply refuses image.build: this version of Hamn cannot build an image yet; build it in the Docker VM and give its name in image.reference");
        if let Some(args) = build["args"].as_object() {
            build["args"] = args.keys().cloned().collect();
        }
    }
    if plan["action"] == "configure" {
        let changes = |setting: &str| plan["changes"].as_array().into_iter().flatten()
            .any(|change| change["key"].as_str().is_some_and(|key| key.starts_with(setting)));
        if changes("rootGiB") {
            warnings.push("the root disk is replaced, since rootGiB changes: every file written outside the data disk is lost");
        } else if changes("image.") {
            warnings.push("the root disk is replaced if this is another image, which a dry run does not look at: every file written outside the data disk is lost then");
        }
    }
    if !warnings.is_empty() {
        plan["warnings"] = warnings.into();
    }
    plan
}

/// `vm up` and `vm down`: the C core finds the workspace's profile and
/// creates, starts, stops or purges it in one call. Its JSON names the
/// profile once the workspace is found, also after a failure, so that the
/// outcome check reads that profile's operation record; after an admission
/// refusal it is the refusal. A successful up or stop answers with the
/// profile's status and the workspace, as `vm start` and `vm stop` answer
/// with the status; a purge answers as `vm delete --purge`.
fn workspace(request: &Request) -> Result<Value> {
    let operation = request.operation();
    let workspace = CString::new(request.workspace.as_deref().unwrap_or_default())
        .map_err(|e| Failure::new("invalidRequest", e))?;
    let mut output = std::ptr::null_mut();
    let mut absent = 0;
    // SAFETY: workspace is NUL-terminated and outlives the call; absent and
    // output are valid places for what C writes.
    let rc = unsafe {
        if operation == "vm up" {
            hamn_control_up(
                workspace.as_ptr(),
                request.cpu.unwrap_or(0),
                request.memory.unwrap_or(0),
                request.disk.unwrap_or(0),
                i32::from(!request.no_git_mount),
                &mut output,
            )
        } else {
            hamn_control_down(workspace.as_ptr(), i32::from(request.purge), &mut absent, &mut output)
        }
    };
    let found = if output.is_null() {
        None
    } else {
        // SAFETY: a non-null result is NUL-terminated JSON owned by this
        // call until hamn_control_free.
        let value = serde_json::from_slice::<Value>(unsafe { CStr::from_ptr(output) }.to_bytes());
        unsafe { hamn_control_free(output) };
        Some(value.map_err(|e| Failure::new("coreProtocol", e))?)
    };
    let profile = found
        .as_ref()
        .and_then(|value| value["profile"].as_str())
        .map(CString::new)
        .transpose()
        .map_err(|e| Failure::new("coreProtocol", e))?;
    if rc != 0 {
        // The operation's reason, taken before the status query below.
        let message = recorded_error();
        let unknown = profile.as_ref().is_some_and(|profile| {
            query(Some(profile)).is_ok_and(|v| v["lastOperation"]["status"] == "outcomeUnknown")
        });
        let mut failure = Failure::new(
            control_failure_code(&operation, rc, unknown),
            if message.is_empty() {
                "C core operation failed"
            } else {
                &message
            },
        );
        if failure.code == "admissionRefused" {
            failure.details = found;
        }
        return Err(failure);
    }
    let found = found.ok_or_else(|| Failure::new("coreProtocol", "missing C result"))?;
    if request.purge {
        return Ok(json!({"profile":found["profile"], "workspace":found["workspace"],
            "deleted":true, "purged":true, "alreadyAbsent":absent != 0}));
    }
    let mut status = query(profile.as_ref())?;
    status["profile"] = found["profile"].clone();
    status["workspace"] = found["workspace"].clone();
    if operation == "vm up" {
        status["dockerHost"] = json!(format!(
            "unix://{}",
            status["dockerSocket"].as_str().unwrap_or_default()
        ));
    }
    Ok(status)
}

/// The error code of a failed hamn_control_apply, by its return value.
fn apply_failure_code(rc: i32) -> &'static str {
    match rc {
        2 => "invalidRequest",
        4 => "conflict",
        // The call cannot say what config.yaml holds; the caller must look.
        5 => "outcomeUnknown",
        130 => "cancelled",
        _ => "operationFailed",
    }
}

/// The error code of a failed control call other than `vm apply`, by its
/// return value and by whether the profile's operation record says the
/// outcome is unknown. A start that found the guest root filesystem damaged
/// knows its own outcome (core/control.h): it changed nothing in the guest.
/// The record can still say outcomeUnknown for an earlier operation that
/// the damage keeps unresolved, and `vm status` shows that separately. A
/// start that admission refused changed nothing either. `vm up` fails as
/// the start it runs, and `vm down` as the stop or purge.
fn control_failure_code(operation: &str, rc: i32, unknown: bool) -> &'static str {
    match rc {
        // vm up and vm down refused the workspace before any change.
        2 if matches!(operation, "vm up" | "vm down") => "invalidRequest",
        6 if matches!(operation, "vm start" | "vm up") => "guestFilesystemDamaged",
        7 if matches!(operation, "vm start" | "vm up") => "admissionRefused",
        // HAMN_CONTROL_STOP_UNCERTAIN of a purge: nothing was deleted, and the
        // VM may still run, as when a soft delete refuses for that reason.
        5 if matches!(operation, "vm delete" | "vm down") => "outcomeUnknown",
        _ if unknown => "outcomeUnknown",
        130 => "cancelled",
        3 => "restartRequired",
        4 => "conflict",
        _ => "operationFailed",
    }
}

fn execute(request: &Request) -> Result<Value> {
    request.validate()?;
    let profile = request
        .profile
        .as_ref()
        .map(|p| CString::new(p.as_str()))
        .transpose()
        .map_err(|e| Failure::new("invalidRequest", e))?;
    let pointer = profile.as_ref().map_or(std::ptr::null(), |p| p.as_ptr());
    if request.operation() == "vm apply" {
        return apply(request, pointer);
    }
    if request.selects_workspace() {
        return workspace(request);
    }
    let cpu = request.cpu.unwrap_or(0);
    let memory = request.memory.unwrap_or(0);
    let disk = request.disk.unwrap_or(0);
    let operation = request.operation();
    let path = request
        .path
        .as_deref()
        .map(CString::new)
        .transpose()
        .map_err(|e| Failure::new("invalidRequest", e))?;
    let manifest = request
        .manifest
        .as_deref()
        .map(CString::new)
        .transpose()
        .map_err(|e| Failure::new("invalidRequest", e))?;
    let mut absent = 0;
    let mut output = std::ptr::null_mut();
    if operation == "vm list" {
        return query(None);
    }
    if operation == "vm access" {
        let directory = match request.workspace.as_deref() {
            Some(".") => Some(std::env::current_dir()
                .map_err(|e| Failure::new("invalidRequest", e))?.into_os_string().into_encoded_bytes()),
            path => path.map(|path| path.as_bytes().to_vec()),
        };
        let directory = directory.map(CString::new).transpose()
            .map_err(|e| Failure::new("invalidRequest", e))?;
        // SAFETY: both optional strings live through the call. The access
        // query never sweeps the profiles that its caller wants to inspect.
        let rc = unsafe {
            hamn_control_access(
                pointer,
                directory.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
                &mut output,
            )
        };
        return query_result(rc, output);
    }
    if operation == "vm status" {
        return query(profile.as_ref());
    }
    if matches!(operation.as_str(), "vm logs" | "vm schema") {
        // SAFETY: pointer is the validated profile, which outlives the call,
        // and output is a valid place for the result pointer.
        let rc = unsafe {
            if operation == "vm logs" {
                hamn_control_logs(pointer, request.tail, &mut output)
            } else {
                hamn_control_schema(&mut output)
            }
        };
        return query_result(rc, output);
    }
    if operation == "vm env" {
        let status = query(profile.as_ref())?;
        if is_service(&status) {
            return Err(no_docker(request.profile.as_deref().unwrap_or_default()));
        }
        return Ok(
            json!({"DOCKER_HOST":format!("unix://{}", status["dockerSocket"].as_str().unwrap_or_default())}),
        );
    }
    let rc = unsafe {
        match operation.as_str() {
            "vm diagnostics" => hamn_control_diagnostics(
                pointer,
                path.as_ref().map_or(std::ptr::null(), |p| p.as_ptr()),
                &mut output,
            ),
            "system upgrade" => hamn_control_upgrade(
                manifest.as_ref().map_or(std::ptr::null(), |m| m.as_ptr()),
                i32::from(request.check),
                i32::from(request.force),
                &mut output,
            ),
            "system uninstall" => hamn_control_uninstall(i32::from(request.yes)),
            "vm start" => hamn_control_start(pointer, cpu, memory, disk, &mut output),
            "vm create" | "vm configure" => hamn_control_configure(
                pointer,
                cpu,
                memory,
                disk,
                i32::from(operation == "vm create"),
                request.rosetta.map_or(-1, i32::from),
            ),
            "vm stop" => hamn_control_stop(pointer),
            "vm delete" if request.purge => hamn_control_purge(pointer, &mut absent),
            "vm delete" => hamn_control_delete(pointer),
            "vm reset" => hamn_control_reset(pointer),
            _ => return Err(Failure::new("unsupportedOperation", &operation)),
        }
    };
    // A refused start's output is the refusal, the details of its failure.
    // After the start of a service it can be the status with more members.
    let mut details = None;
    if !output.is_null() {
        let value = serde_json::from_slice(unsafe { CStr::from_ptr(output) }.to_bytes());
        unsafe { hamn_control_free(output) };
        if rc == 0 {
            return value.map_err(|e| Failure::new("coreProtocol", e));
        }
        details = value.ok();
    }
    if rc != 0 {
        // The operation's reason, taken before the status query below: that
        // query forgets it and can record a reason of its own.
        let message = recorded_error();
        let unknown = operation.starts_with("vm ")
            && query(profile.as_ref())
                .is_ok_and(|v| v["lastOperation"]["status"] == "outcomeUnknown");
        let mut failure = Failure::new(
            control_failure_code(&operation, rc, unknown),
            if message.is_empty() {
                "C core operation failed"
            } else {
                &message
            },
        );
        if operation == "vm start" {
            failure.details = details;
        }
        return Err(failure);
    }
    if operation.starts_with("system ") {
        Ok(json!({"completed":true}))
    } else if operation == "vm delete" && request.purge {
        Ok(json!({"deleted":true,"purged":true,"alreadyAbsent":absent != 0}))
    } else if operation == "vm delete" {
        Ok(json!({"deleted":true}))
    } else if operation == "vm stop" {
        // It stops also what has a configuration that cannot be read, and the
        // caller must not take a stop that worked for one that failed.
        query(profile.as_ref()).or_else(|error| {
            Ok(json!({"name":request.profile, "state":"stopped", "statusError":error.message}))
        })
    } else {
        query(profile.as_ref())
    }
}

fn protocol_descriptor(fd: i32) -> i32 {
    unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) }
}

/// The signals that cancel a worker (util/proc.h): SIGINT, SIGTERM and
/// SIGHUP. call_executable starts a worker with them blocked; worker()
/// unblocks them once its handler is installed.
fn cancellation_signals() -> libc::sigset_t {
    // SAFETY: sigemptyset and sigaddset only write this local set, and each
    // number is a valid signal.
    unsafe {
        let mut signals = std::mem::zeroed();
        libc::sigemptyset(&mut signals);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut signals, signal);
        }
        signals
    }
}

pub fn worker() -> i32 {
    // A cancellation signal that arrived during startup is pending, blocked
    // since exec. Unblocking only after the handler exists delivers it to the
    // handler: a cancellation, not a death by the default action. Commands the
    // C core starts later inherit the unblocked mask.
    let signals = cancellation_signals();
    if unsafe { proc_cancel_install() } != 0
        || unsafe { libc::sigprocmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut()) } != 0
    {
        return 1;
    }
    let mut input = Vec::new();
    let request = std::io::stdin()
        .take(65537)
        .read_to_end(&mut input)
        .map_err(|e| Failure::new("coreProtocol", e))
        .and_then(|_| {
            if input.len() > 65536 {
                return Err(Failure::new("coreProtocol", "request too large"));
            }
            serde_json::from_slice::<Request>(&input).map_err(|e| Failure::new("coreProtocol", e))
        });
    // Keep C printf/logging out of the machine protocol; never parse CLI text.
    // A VM supervisor outlives the worker. Its exec must close this protocol
    // descriptor, otherwise the frontend never observes EOF after completion.
    let saved = protocol_descriptor(libc::STDOUT_FILENO);
    if saved < 0 || unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
        return 1;
    }
    if let Ok(path) = CString::new(
        std::env::args()
            .nth(2)
            .or_else(|| std::env::args().next())
            .unwrap_or_default(),
    ) {
        unsafe { cli_set_invocation_path(path.as_ptr()) };
    }
    let result = request.and_then(|r| execute(&r));
    unsafe {
        libc::fflush(std::ptr::null_mut());
        libc::dup2(saved, libc::STDOUT_FILENO);
        libc::close(saved);
    }
    let text = serde_json::to_vec(&result).expect("serializable worker result");
    if std::io::stdout().write_all(&text).is_err() {
        return 1;
    }
    0
}

async fn capture(
    mut reader: impl AsyncRead + Unpin,
    limit: usize,
    truncate: bool,
) -> std::io::Result<Vec<u8>> {
    let mut result = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(result);
        }
        let available = limit.saturating_sub(result.len());
        result.extend_from_slice(&buffer[..count.min(available)]);
        if count > available && !truncate {
            return Err(std::io::Error::other("worker response too large"));
        }
    }
}

pub async fn call(request: &Request) -> Result<Value> {
    let executable = std::env::current_exe().map_err(|e| Failure::new("coreUnavailable", e))?;
    let result = call_executable(request, executable.as_os_str(), None, None).await;
    if matches!(request.operation().as_str(), "vm start" | "vm up")
        && result.as_ref().is_err_and(|e| e.code == "restartRequired")
    {
        let invocation = std::env::args_os().next().unwrap_or_default();
        return call_executable(request, &invocation, None, None).await;
    }
    result
}

pub async fn call_control(
    request: &Request,
    cancel: &tokio_util::sync::CancellationToken,
    events: Option<&crate::stream::Events>,
) -> Result<Value> {
    if cancel.is_cancelled() {
        return Err(Failure::new(
            "cancelled",
            "operation cancelled before dispatch",
        ));
    }
    let executable = std::env::current_exe().map_err(|e| Failure::new("coreUnavailable", e))?;
    let result = call_executable(request, executable.as_os_str(), Some(cancel), events).await;
    if matches!(request.operation().as_str(), "vm start" | "vm up")
        && result.as_ref().is_err_and(|e| e.code == "restartRequired")
        && !cancel.is_cancelled()
    {
        let invocation = std::env::args_os().next().unwrap_or_default();
        return call_executable(request, &invocation, Some(cancel), events).await;
    }
    result
}

async fn live_error(
    mut reader: impl AsyncRead + std::os::fd::AsRawFd + Unpin,
    events: Option<&crate::stream::Events>,
    headless: bool,
    worker_done: &tokio_util::sync::CancellationToken,
) -> std::io::Result<Vec<u8>> {
    // Background SSH masters may inherit stderr. Only the exact worker owns
    // operation completion. After reaping, snapshot the queued byte count and
    // drain exactly that tail. Renderer backpressure cannot consume a deadline,
    // and a descendant cannot prolong completion by holding or writing stderr.
    let mut remaining = None;
    let mut saved = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        if remaining == Some(0) {
            return Ok(saved);
        }
        let capacity = remaining.unwrap_or(buffer.len()).min(buffer.len());
        let n = tokio::select! {
            biased;
            _ = worker_done.cancelled(), if remaining.is_none() => {
                let mut queued: libc::c_int = 0;
                if unsafe { libc::ioctl(reader.as_raw_fd(), libc::FIONREAD, &mut queued) } < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                remaining = Some(queued.max(0) as usize);
                continue;
            },
            n = reader.read(&mut buffer[..capacity]) => n?,
        };
        if n == 0 {
            return Ok(saved);
        }
        if let Some(remaining) = &mut remaining {
            *remaining -= n;
        }
        // Keep the final diagnostic if the worker exits without a response.
        // Logs already delivered to the UI are retained by its own bounded log.
        saved.extend_from_slice(&buffer[..n]);
        if saved.len() > 8192 {
            saved.drain(..saved.len() - 8192);
        }
        if headless {
            let _ = std::io::stderr().write_all(&buffer[..n]);
        }
        if let Some(events) = events.filter(|_| !headless) {
            // Backpressure preserves a burst when the renderer is temporarily
            // busy. A disconnected renderer must still allow worker reaping.
            let _ = events
                .send(json!({"type":"log", "text":String::from_utf8_lossy(&buffer[..n])}))
                .await;
        }
    }
}

async fn call_executable(
    request: &Request,
    executable: &std::ffi::OsStr,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    events: Option<&crate::stream::Events>,
) -> Result<Value> {
    // The child stderr is a pipe even in a terminal. TUI logs and redirected
    // headless output stay line-oriented; only interactive headless uses bars.
    use std::io::IsTerminal;
    let mut command = tokio::process::Command::new(executable);
    command
        .env(
            "HAMN_UPDATE_PROGRESS",
            if request.headless && std::io::stderr().is_terminal() {
                "1"
            } else {
                "0"
            },
        )
        .arg("__core-worker")
        .arg(std::env::args_os().next().unwrap_or_default())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(cancel.is_none());
    // Until worker() installs its handler, the SIGTERM below (which can follow
    // spawn at once) or a terminal's SIGINT would end the worker by default
    // action. Blocked from exec on, such a signal waits for that handler.
    let blocked = cancellation_signals();
    // SAFETY: the closure runs in the child between fork and exec and calls
    // only sigprocmask, which is async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            if libc::sigprocmask(libc::SIG_BLOCK, &blocked, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command
        .spawn()
        .map_err(|e| Failure::new("coreUnavailable", e))?;
    let mut input = child.stdin.take().unwrap();
    input
        .write_all(&serde_json::to_vec(request).unwrap())
        .await
        .map_err(|e| Failure::new("coreProtocol", e))?;
    drop(input);
    let output = child.stdout.take().unwrap();
    let error = child.stderr.take().unwrap();
    let worker_done = tokio_util::sync::CancellationToken::new();
    let wait =
        async {
            let status = async {
            if let Some(cancel) = cancel {
                tokio::select! {
                    status = child.wait() => return status,
                    _ = cancel.cancelled() => {},
                    _ = tokio::time::sleep(std::time::Duration::from_secs(request.timeout)) => {},
                }
                // try_wait reaps an exited child. Otherwise its PID cannot be reused
                // before our wait, so SIGTERM targets this exact owned worker.
                if let Some(status) = child.try_wait()? { return Ok(status); }
                if let Some(pid) = child.id() { unsafe { libc::kill(pid as i32, libc::SIGTERM); } }
            }
            child.wait().await
        }.await;
            worker_done.cancel();
            status
        };
    let (status, output, error) = tokio::try_join!(
        wait,
        capture(output, 1024 * 1024, false),
        live_error(error, events, request.headless, &worker_done)
    )
    .map_err(|e| Failure::new("coreProtocol", e))?;
    if !status.success() {
        return Err(Failure::new(
            "outcomeUnknown",
            format!("worker {status}: {}", String::from_utf8_lossy(&error)),
        ));
    }
    serde_json::from_slice(&output).map_err(|e| Failure::new("coreProtocol", e))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;

    #[tokio::test]
    async fn cancellation_waits_for_the_owned_workers_cleanup_result() {
        let fixture = worker_lifetime_tests::Fixture::new("cancel-cleanup", "CANCEL_CLEANUP");
        let cancel = tokio_util::sync::CancellationToken::new();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(8);
        let request = Request {
            timeout: 20,
            ..Default::default()
        };
        let done = tokio_util::sync::CancellationToken::new();
        let call = async {
            let result =
                call_executable(&request, fixture.worker.as_os_str(), Some(&cancel), Some(&sender)).await;
            done.cancel();
            result
        };
        let trigger = async {
            tokio::select! {
                event = receiver.recv() => assert_eq!(event.unwrap()["text"], "ready\n"),
                _ = done.cancelled() => panic!("fixture worker exited before installing its cancellation handler"),
            }
            cancel.cancel();
        };
        let (result, _) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
            tokio::join!(call, trigger)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap()["cleanup"], "completed");
    }

    #[test]
    fn a_failed_apply_is_classified_by_what_it_left() {
        // 1 and every value without a meaning of its own leave config.yaml
        // as it was; only 5 leaves the outcome open.
        for (rc, code) in [
            (2, "invalidRequest"),
            (4, "conflict"),
            (5, "outcomeUnknown"),
            (130, "cancelled"),
            (1, "operationFailed"),
            (3, "operationFailed"),
            (-1, "operationFailed"),
            (131, "operationFailed"),
        ] {
            assert_eq!(apply_failure_code(rc), code, "{rc}");
        }
    }

    #[test]
    fn a_plan_names_build_arguments_and_says_what_is_lost() {
        let plan = |action: &str, keys: &[&str], image: Value| {
            let changes: Vec<_> = keys.iter().map(|key| json!({"key":key})).collect();
            service_plan(json!({"kind":"Service", "action":action, "changes":changes,
                "definition":{"image":image, "env":["MODE"]}}))
        };
        let reference = json!({"profile":"default", "reference":"nginx"});
        let built = plan("create", &[], json!({"profile":"default",
            "build":{"context":"/app", "args":{"NPM_TOKEN":"canary", "MODE":"canary"}}}));
        assert!(!built.to_string().contains("canary"), "{built}");
        let mut names: Vec<_> = built["definition"]["image"]["build"]["args"].as_array().unwrap().iter()
            .map(|name| name.as_str().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["MODE", "NPM_TOKEN"]);
        assert!(built["definition"]["image"]["build"]["context"] == "/app" && built["definition"]["env"] == json!(["MODE"]));
        assert!(built["warnings"][0].as_str().unwrap().contains("cannot build an image"), "{built}");
        // Without arguments none appear.
        let bare = plan("create", &[], json!({"build":{"context":"/app"}}));
        assert_eq!(bare["definition"]["image"]["build"], json!({"context":"/app"}));
        for (action, keys, lost) in [
            ("configure", &["cpus", "rootGiB"][..], Some("is replaced, since")),
            ("configure", &["image.reference", "rootGiB"], Some("is replaced, since")),
            ("configure", &["image.reference"], Some("is replaced if")),
            ("configure", &["image.profile"], Some("is replaced if")),
            ("configure", &["cpus", "env", "data.sizeGiB"], None),
            ("create", &[], None),
            ("none", &[], None),
        ] {
            let plan = plan(action, keys, reference.clone());
            match lost {
                Some(text) => assert!(plan["warnings"].as_array().is_some_and(|all| all.len() == 1)
                    && plan["warnings"][0].as_str().unwrap().contains(text), "{keys:?}: {plan}"),
                None => assert!(plan.get("warnings").is_none(), "{keys:?}: {plan}"),
            }
            assert_eq!(plan["definition"]["image"], reference);
        }
        // The plan of a Docker VM has neither member.
        let docker = json!({"profile":"work", "action":"configure", "changes":[{"key":"cpus"}], "dryRun":true});
        assert_eq!(service_plan(docker.clone()), docker);
    }

    #[test]
    fn a_damaged_guest_filesystem_is_its_own_failure_only_for_start() {
        // A start that found the damage changed nothing, so an earlier
        // unknown outcome does not hide it; every other code keeps its
        // order, and 6 means nothing of its own outside a start.
        for (operation, rc, unknown, code) in [
            ("vm start", 6, false, "guestFilesystemDamaged"),
            ("vm start", 6, true, "guestFilesystemDamaged"),
            ("vm start", 1, true, "outcomeUnknown"),
            ("vm start", 1, false, "operationFailed"),
            ("vm start", 130, false, "cancelled"),
            ("vm start", 3, false, "restartRequired"),
            ("vm start", 7, false, "admissionRefused"),
            ("vm start", 7, true, "admissionRefused"),
            ("vm stop", 7, false, "operationFailed"),
            ("vm stop", 6, false, "operationFailed"),
            ("vm stop", 6, true, "outcomeUnknown"),
            ("vm create", 4, false, "conflict"),
            ("system upgrade", 6, false, "operationFailed"),
        ] {
            assert_eq!(control_failure_code(operation, rc, unknown), code, "{operation} {rc} {unknown}");
        }
    }

    #[test]
    fn a_purge_that_cannot_confirm_the_stop_leaves_the_outcome_open() {
        for (operation, rc, unknown, code) in [
            ("vm delete", 5, false, "outcomeUnknown"),
            ("vm delete", 1, false, "operationFailed"),
            ("vm delete", 1, true, "outcomeUnknown"),
            ("vm stop", 5, false, "operationFailed"),
            ("vm reset", 5, false, "operationFailed"),
        ] {
            assert_eq!(control_failure_code(operation, rc, unknown), code, "{operation} {rc} {unknown}");
        }
    }

    #[test]
    fn vm_up_fails_as_a_start_and_vm_down_as_a_purge() {
        for (operation, rc, unknown, code) in [
            ("vm up", 2, false, "invalidRequest"),
            ("vm down", 2, false, "invalidRequest"),
            ("vm up", 4, false, "conflict"),
            // As for every control call, an earlier unknown outcome of the
            // profile stays visible over a refusal that changed nothing.
            ("vm up", 4, true, "outcomeUnknown"),
            ("vm up", 130, false, "cancelled"),
            ("vm down", 4, false, "conflict"),
            ("vm up", 7, false, "admissionRefused"),
            ("vm up", 6, true, "guestFilesystemDamaged"),
            ("vm up", 3, false, "restartRequired"),
            ("vm up", 1, true, "outcomeUnknown"),
            ("vm up", 1, false, "operationFailed"),
            ("vm down", 5, false, "outcomeUnknown"),
            ("vm down", 7, false, "operationFailed"),
            ("vm start", 2, false, "operationFailed"),
        ] {
            assert_eq!(control_failure_code(operation, rc, unknown), code, "{operation} {rc} {unknown}");
        }
    }

    #[test]
    fn background_exec_cannot_keep_worker_protocol_open() {
        let (mut reader, writer) = UnixStream::pair().unwrap();
        let saved = protocol_descriptor(writer.as_raw_fd());
        assert!(saved >= 0);
        let saved = unsafe { OwnedFd::from_raw_fd(saved) };
        let mut child = std::process::Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        drop(writer);
        drop(saved);
        // Parallel tests may briefly inherit this socket between fork and exec.
        // Await EOF while cat is still alive: a leaked descriptor still times out,
        // but an unrelated child completing exec must not make this check flaky.
        reader.set_nonblocking(true).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut fd = libc::pollfd {
            fd: reader.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let rc = unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as i32) };
            if rc >= 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
                || remaining.is_zero()
            {
                break;
            }
        }
        let result = std::io::Read::read(&mut reader, &mut [0]);
        let alive = child.try_wait().unwrap().is_none();
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(alive);
        assert_eq!(result.unwrap(), 0, "EOF must not depend on daemon exit");
    }
}

#[cfg(test)]
#[path = "core_worker_tests.rs"]
mod worker_lifetime_tests;
