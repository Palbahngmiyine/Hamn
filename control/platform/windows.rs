//! Windows backend: WSL 2 distributions the user installed (Requirement 5).
//!
//! Hamn owns no state here: WSL owns each distribution, and Hamn reads and
//! changes it only by running `wsl.exe`. Every decision about its output is
//! a pure function in `wsl_parse`, tested on every OS; this file only runs
//! the processes. The policy table admits `vm list|status|start|stop`; any
//! other operation is refused here too rather than trusting the caller.
//!
//! Deadlines: `vm list` and `vm status` stop at the request's timeout.
//! `vm start` and `vm stop` arrive through `call_control`, which `service`
//! does not wrap in a timeout, so they also stop at the request's timeout
//! or when `cancel` fires, with `outcomeUnknown`.

use super::{CURRENT, policy, wsl_parse};
use crate::model::{Failure, Request, Result};
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// `CREATE_NO_WINDOW`: a `wsl.exe` child gets no console of its own.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// How often `vm start` reads the list while it waits for `Running`.
const START_POLL: Duration = Duration::from_millis(250);
/// The most characters of `wsl.exe`'s own message a failure quotes.
const DETAIL_CHARS: usize = 300;
/// The most holder output read while looking for its ready line; the
/// holder's shell prints only that line, so more means something else ran.
const HOLDER_OUTPUT_LIMIT: usize = 64 * 1024;

pub(super) async fn call(request: &Request) -> Result<Value> {
    let operation = request.operation();
    let deadline = deadline(request);
    match operation.as_str() {
        "vm list" => {
            let distros = list(deadline, None).await?;
            Ok(Value::Array(distros.iter().map(wsl_parse::Distro::row).collect()))
        }
        "vm status" => {
            let distros = list(deadline, None).await?;
            Ok(wsl_parse::find(&distros, profile(request)?)?.row())
        }
        _ => Err(not_on_windows(&operation)),
    }
}

pub(super) async fn call_control(
    request: &Request,
    cancel: &CancellationToken,
    _events: Option<&crate::stream::Events>,
) -> Result<Value> {
    let operation = request.operation();
    let deadline = deadline(request);
    match operation.as_str() {
        "vm start" => start(request, deadline, cancel).await,
        "vm stop" => stop(request, deadline, cancel).await,
        _ => Err(not_on_windows(&operation)),
    }
}

/// `DOCKER_HOST` when set and non-empty, else Docker's named pipe.
pub(super) async fn docker_endpoint(_request: &Request) -> Result<String> {
    wsl_parse::docker_endpoint(std::env::var_os("DOCKER_HOST").as_deref())
}

pub(super) fn version() -> &'static str {
    env!("HAMN_VERSION_STR")
}

/// Starts the distribution and keeps it running after Hamn exits.
///
/// WSL stops a distribution about 8 seconds after its last instance closes
/// (Microsoft, wsl-config, "The 8 second rule for configuration changes";
/// `[general] instanceIdleTimeout`, default 15000 ms). Changing that limit
/// means editing the global `.wslconfig`, which this spec rules out, so
/// `vm start` holds one instance open instead: a detached `wsl.exe` running
/// `sleep` that outlives Hamn. `vm stop` (`--terminate`) ends it with the
/// distribution. A holder is started even when the distribution is already
/// `Running`, since that may be only another shell that will close; so each
/// `vm start` adds one idle holder until the next `vm stop`.
async fn start(request: &Request, deadline: Instant, cancel: &CancellationToken) -> Result<Value> {
    wsl_parse::check_start(request)?;
    let distros = list(deadline, Some(cancel)).await?;
    let distro = wsl_parse::find(&distros, profile(request)?)?;
    wsl_parse::check_targetable(distro)?;
    // WSL's own spelling: Hamn's lookup ignores case, as WSL's does.
    let name = distro.name.as_str();
    let mut holder = hold(name)?;
    let outcome = wait_until_running(name, &mut holder, deadline, cancel).await;
    if outcome.is_err() {
        // The start did not finish: do not leave a holder keeping it alive.
        let _ = holder.start_kill();
    }
    // On success the holder is dropped without being killed and keeps running.
    outcome
}

async fn wait_until_running(
    name: &str,
    holder: &mut Child,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Value> {
    wait_for_holder(name, holder, deadline, cancel).await?;
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Err(interrupted(true, "cancelled")),
            _ = tokio::time::sleep_until(deadline) => return Err(interrupted(true, "deadline exceeded")),
            status = holder.wait() => return Err(holder_exited(name, status)),
            _ = tokio::time::sleep(START_POLL) => {}
        }
        let distros = list(deadline, Some(cancel)).await?;
        let distro = wsl_parse::find(&distros, name)?;
        if !distro.running() {
            continue;
        }
        // `Running` may still be the holder's instance just before WSL
        // notices it ended: succeed only while the holder is alive.
        return match holder.try_wait() {
            Ok(None) => Ok(distro.row()),
            Ok(Some(status)) => Err(holder_exited(name, Ok(status))),
            Err(error) => Err(holder_exited(name, Err(error))),
        };
    }
}

/// Waits until the holder's shell reports, inside the distribution, that
/// its `sleep` runs (after `exec`; see `wsl_parse::holder_script`): a
/// holder that fails there (no `sleep`, a `sleep` that cannot `exec`, or a
/// distribution that cannot start) is seen here, not after Hamn reported
/// success on a `Running` that belongs to another process.
async fn wait_for_holder(
    name: &str,
    holder: &mut Child,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<()> {
    let mut stdout = holder
        .stdout
        .take()
        .ok_or_else(|| holder_exited(name, Err(std::io::Error::other("no stdout pipe"))))?;
    let mut seen = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        let read = tokio::select! {
            _ = cancel.cancelled() => return Err(interrupted(true, "cancelled")),
            _ = tokio::time::sleep_until(deadline) => return Err(interrupted(true, "deadline exceeded")),
            read = stdout.read(&mut chunk) => read,
        };
        match read {
            Ok(count) if count > 0 => {
                seen.extend_from_slice(&chunk[..count]);
                if wsl_parse::holder_ready(&seen) {
                    return Ok(());
                }
                if seen.len() > HOLDER_OUTPUT_LIMIT {
                    return Err(unavailable(format!(
                        "the wsl.exe holding {name} open printed {} bytes without its ready line",
                        seen.len()
                    )));
                }
            }
            // End of output or a read error: the holder is ending. Output
            // that cannot be decoded is `coreProtocol` (Requirement 5.5).
            _ => {
                let printed = wsl_parse::decode(&seen)?;
                let status = tokio::select! {
                    _ = cancel.cancelled() => return Err(interrupted(true, "cancelled")),
                    _ = tokio::time::sleep_until(deadline) => return Err(interrupted(true, "deadline exceeded")),
                    status = holder.wait() => status,
                };
                let printed: String = printed.trim().chars().take(DETAIL_CHARS).collect();
                return Err(unavailable(format!("{}: {printed}", holder_exited_text(name, status))));
            }
        }
    }
}

fn holder_exited(name: &str, status: std::io::Result<std::process::ExitStatus>) -> Failure {
    unavailable(format!(
        "{}; run wsl --distribution {name} to see WSL's own message",
        holder_exited_text(name, status)
    ))
}

fn holder_exited_text(name: &str, status: std::io::Result<std::process::ExitStatus>) -> String {
    let status = status.map_or_else(|error| error.to_string(), |status| status.to_string());
    format!("the wsl.exe holding {name} open exited ({status})")
}

/// The detached process that keeps one instance of `name` open, running
/// `wsl_parse::holder_script`.
fn hold(name: &str) -> Result<Child> {
    let script = wsl_parse::holder_script();
    let mut command = Command::new("wsl.exe");
    command
        .args(["--distribution", name, "--exec", "/bin/sh", "-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    command.spawn().map_err(|error| unavailable(format!("cannot run wsl.exe: {error}")))
}

/// Stops only this distribution (`wsl.exe --terminate`), never `--shutdown`.
/// Only `Stopped` skips `--terminate`; a transitional state such as
/// `Exporting` is terminated like `Running`.
async fn stop(request: &Request, deadline: Instant, cancel: &CancellationToken) -> Result<Value> {
    let distros = list(deadline, Some(cancel)).await?;
    let distro = wsl_parse::find(&distros, profile(request)?)?;
    wsl_parse::check_targetable(distro)?;
    let name = distro.name.as_str();
    if distro.stopped() {
        return Ok(distro.row());
    }
    run(&["--terminate", name], deadline, Some(cancel)).await?;
    let distros = list(deadline, Some(cancel)).await?;
    Ok(wsl_parse::find(&distros, name)?.row())
}

/// The registered distributions. With none, `--list --verbose` fails with
/// only a localized sentence; then an empty `--list --all --quiet` makes
/// `[]` (`wsl_parse::list_after_failure`). A deadline or `cancel` during
/// either list is reported as such, never as the verbose failure.
async fn list(deadline: Instant, cancel: Option<&CancellationToken>) -> Result<Vec<wsl_parse::Distro>> {
    const VERBOSE: &[&str] = &["--list", "--verbose"];
    const QUIET: &[&str] = &["--list", "--all", "--quiet"];
    let verbose = output(VERBOSE, deadline, cancel).await?;
    if verbose.status.success() {
        return wsl_parse::parse_list_verbose(&wsl_parse::decode(&verbose.stdout)?);
    }
    let failure = exit_failure(VERBOSE, &verbose);
    let quiet = output(QUIET, deadline, cancel).await?;
    let quiet = if quiet.status.success() {
        wsl_parse::decode(&quiet.stdout)
    } else {
        Err(exit_failure(QUIET, &quiet))
    };
    wsl_parse::list_after_failure(failure, quiet)
}

/// `wsl.exe <args>`'s decoded standard output; a non-zero exit is
/// `platformUnavailable` quoting `wsl.exe`'s message.
async fn run(args: &[&str], deadline: Instant, cancel: Option<&CancellationToken>) -> Result<String> {
    let output = output(args, deadline, cancel).await?;
    if !output.status.success() {
        return Err(exit_failure(args, &output));
    }
    wsl_parse::decode(&output.stdout)
}

/// `wsl.exe <args>`'s exit status and output, whatever the status. A child
/// still running at the deadline or on `cancel` is killed (`kill_on_drop`).
/// Only managed operations pass `cancel`, so its presence selects
/// `outcomeUnknown`.
async fn output(
    args: &[&str],
    deadline: Instant,
    cancel: Option<&CancellationToken>,
) -> Result<std::process::Output> {
    let mut command = Command::new("wsl.exe");
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);
    let child = command
        .spawn()
        .map_err(|error| unavailable(format!("cannot run wsl.exe: {error}")))?;
    let cancelled = async {
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        output = child.wait_with_output() => output
            .map_err(|error| unavailable(format!("wsl.exe {} failed: {error}", args.join(" ")))),
        _ = tokio::time::sleep_until(deadline) => Err(interrupted(cancel.is_some(), "deadline exceeded")),
        _ = cancelled => Err(interrupted(true, "cancelled")),
    }
}

/// `platformUnavailable` for a `wsl.exe <args>` that exited non-zero.
fn exit_failure(args: &[&str], output: &std::process::Output) -> Failure {
    // wsl.exe may write its message to either stream, in either encoding.
    let message = [&output.stderr, &output.stdout]
        .into_iter()
        .map(|bytes| wsl_parse::decode(bytes).unwrap_or_else(|_| String::from_utf8_lossy(bytes).replace('\0', "")))
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default();
    let message: String = message.trim().chars().take(DETAIL_CHARS).collect();
    unavailable(format!("wsl.exe {} exited with {}: {message}", args.join(" "), output.status))
}

fn deadline(request: &Request) -> Instant {
    Instant::now() + Duration::from_secs(request.timeout)
}

/// The distribution a `vm status|start|stop` request names; `validate`
/// already requires it, so this only guards a direct caller.
fn profile(request: &Request) -> Result<&str> {
    request
        .profile
        .as_deref()
        .ok_or_else(|| Failure::new("invalidRequest", "an explicit --profile naming the WSL distribution is required"))
}

/// Requirement 5.6: `wsl.exe` missing or failing, with what a person can do.
fn unavailable(problem: String) -> Failure {
    Failure::new(
        "platformUnavailable",
        format!("{problem}. Check that WSL works with: wsl --status (install it with: wsl --install)"),
    )
}

fn interrupted(managed: bool, what: &str) -> Failure {
    let code = match (managed, what) {
        (true, _) => "outcomeUnknown",
        (false, "cancelled") => "cancelled",
        (false, _) => "timeout",
    };
    Failure::new(code, format!("wsl.exe {what}"))
}

fn not_on_windows(operation: &str) -> Failure {
    policy::unsupported(
        CURRENT,
        operation,
        "on Windows Hamn only lists, starts and stops existing WSL 2 distributions",
    )
}
