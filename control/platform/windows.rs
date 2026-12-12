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

use super::wsl_parse::{self, DETAIL_CHARS, unavailable};
use super::{CURRENT, policy};
use crate::model::{Failure, Request, Result};
use serde_json::Value;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Child;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// `CREATE_NO_WINDOW`: a `wsl.exe` child gets no console of its own.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// How often `vm start` reads the list while it waits for `Running`.
const START_POLL: Duration = Duration::from_millis(250);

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
/// `vm start` holds one instance open instead (design.md C5, D-6), judged
/// only on the host:
///
/// 1. The probe, `wsl.exe --exec sleep 0` (`wsl_parse::probe_args`), must
///    exit 0: the distribution starts and its PATH has a `sleep` that runs.
/// 2. The holder, `wsl.exe --exec sleep <seconds>`
///    (`wsl_parse::holder_args`), is started detached with no pipes.
/// 3. Every `START_POLL`, the list and then the holder's exit status decide
///    (`wsl_parse::start_step`): an exited holder fails, `Running` with a
///    live holder succeeds, anything else waits.
///
/// A failure, the deadline or `cancel` kills the holder; on success it is
/// dropped without being killed and keeps running. A holder that ends after
/// the success is not noticed. A holder is started even when the
/// distribution is already `Running`, since that may be only another shell
/// that will close; so each `vm start` adds one idle holder until the next
/// `vm stop` (`--terminate`) ends them all with the distribution.
async fn start(request: &Request, deadline: Instant, cancel: &CancellationToken) -> Result<Value> {
    wsl_parse::check_start(request)?;
    let distros = list(deadline, Some(cancel)).await?;
    let distro = wsl_parse::find(&distros, profile(request)?)?;
    wsl_parse::check_targetable(distro)?;
    // WSL's own spelling: Hamn's lookup ignores case, as WSL's does.
    let name = distro.name.as_str();
    let probe = output(&wsl_parse::probe_args(name), deadline, Some(cancel)).await?;
    wsl_parse::probe_result(name, &probe)?;
    let mut holder = hold(name)?;
    let outcome = wait_until_running(name, &mut holder, deadline, cancel).await;
    if outcome.is_err() {
        // The start did not finish: do not leave a holder keeping it alive.
        let _ = holder.start_kill();
    }
    outcome
}

async fn wait_until_running(
    name: &str,
    holder: &mut Child,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Value> {
    loop {
        let interruption = tokio::select! {
            _ = cancel.cancelled() => Some(interrupted(true, "cancelled")),
            _ = tokio::time::sleep_until(deadline) => Some(interrupted(true, "deadline exceeded")),
            _ = tokio::time::sleep(START_POLL) => None,
        };
        if let Some(interruption) = interruption {
            // A holder that already exited is the known cause.
            let exit = holder.try_wait().ok().flatten();
            return Err(wsl_parse::start_interrupted(name, exit, interruption));
        }
        // A failed list (a deadline or cancel inside it too) still reports a
        // holder that has exited; see `wsl_parse::start_poll`.
        let polled = wsl_parse::start_poll(name, list(deadline, Some(cancel)), || holder.try_wait()).await;
        if let Some(row) = polled? {
            return Ok(row);
        }
    }
}

/// The detached `wsl.exe` that keeps one instance of `name` open, with no
/// pipes: nothing it prints is read.
fn hold(name: &str) -> Result<Child> {
    let mut command = wsl_parse::wsl_command("wsl.exe", &wsl_parse::holder_args(name));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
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
    wsl_parse::list(|args| output(args, deadline, cancel), exit_failure).await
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
/// still running at the deadline or on `cancel` is killed (`kill_on_drop`),
/// and so is one whose either stream passes `wsl_parse::OUTPUT_LIMIT`
/// (`platformUnavailable`). `wsl_parse::wsl_command` asks it for UTF-8.
/// Only managed operations pass `cancel`, so its presence selects
/// `outcomeUnknown`.
async fn output(
    args: &[&str],
    deadline: Instant,
    cancel: Option<&CancellationToken>,
) -> Result<std::process::Output> {
    let mut command = wsl_parse::wsl_command("wsl.exe", args);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .creation_flags(CREATE_NO_WINDOW);
    let mut child = command
        .spawn()
        .map_err(|error| unavailable(format!("cannot run wsl.exe: {error}")))?;
    let (stdout, stderr) = child.stdout.take().zip(child.stderr.take()).ok_or_else(|| unavailable("wsl.exe has no output pipes".into()))?;
    let cancelled = async {
        match cancel {
            Some(cancel) => cancel.cancelled().await,
            None => std::future::pending().await,
        }
    };
    let finished = async {
        let (stdout, stderr) = wsl_parse::collect_output(stdout, stderr, wsl_parse::OUTPUT_LIMIT).await?;
        let status = child
            .wait()
            .await
            .map_err(|error| unavailable(format!("wsl.exe {} failed: {error}", args.join(" "))))?;
        Ok::<_, Failure>(std::process::Output { status, stdout, stderr })
    };
    let result = tokio::select! {
        result = finished => result,
        _ = tokio::time::sleep_until(deadline) => Err(interrupted(cancel.is_some(), "deadline exceeded")),
        _ = cancelled => Err(interrupted(true, "cancelled")),
    };
    if result.is_err() {
        // Over the limit, or interrupted: end the child now, not at drop.
        let _ = child.start_kill();
    }
    result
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

/// A deadline or cancel; `wsl_parse::interrupted` recognizes these codes.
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

#[cfg(all(test, windows))]
mod tests {
    /// Windows CI requires this test by name, so a test filter that selects
    /// nothing cannot pass. It also shows that `windows-sys` links.
    #[test]
    fn windows_ci_runs_windows_tests() {
        // SAFETY: takes no argument and cannot fail.
        let id = unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessId() };
        assert_eq!(id, std::process::id());
    }
}
