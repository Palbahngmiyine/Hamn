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
use tokio::process::{Child, Command};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// `CREATE_NO_WINDOW`: a `wsl.exe` child gets no console of its own.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// How often `vm start` reads the list while it waits for `Running`.
const START_POLL: Duration = Duration::from_millis(250);
/// The most characters of `wsl.exe`'s own message a failure quotes.
const DETAIL_CHARS: usize = 300;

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
/// distribution. A distribution already `Running` gets no second holder,
/// so repeated starts do not pile holders up; one running only because of
/// another process stays as long as that process does.
async fn start(request: &Request, deadline: Instant, cancel: &CancellationToken) -> Result<Value> {
    wsl_parse::check_start(request)?;
    let name = profile(request)?;
    let distros = list(deadline, Some(cancel)).await?;
    let distro = wsl_parse::find(&distros, name)?;
    wsl_parse::check_targetable(distro)?;
    if distro.running() {
        return Ok(distro.row());
    }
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
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Err(interrupted(true, "cancelled")),
            _ = tokio::time::sleep_until(deadline) => return Err(interrupted(true, "deadline exceeded")),
            status = holder.wait() => {
                let status = status.map_or_else(|error| error.to_string(), |status| status.to_string());
                return Err(unavailable(format!(
                    "wsl.exe exited ({status}) before {name} was running; run wsl --distribution {name} to see WSL's own message"
                )));
            }
            _ = tokio::time::sleep(START_POLL) => {}
        }
        let distros = list(deadline, Some(cancel)).await?;
        let distro = wsl_parse::find(&distros, name)?;
        if distro.running() {
            return Ok(distro.row());
        }
    }
}

/// The detached process that keeps one instance of `name` open.
/// `/bin/sleep` exists in GNU coreutils and BusyBox distributions alike.
fn hold(name: &str) -> Result<Child> {
    let mut command = Command::new("wsl.exe");
    command
        .args(["--distribution", name, "--exec", "/bin/sleep", "2147483647"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    command.spawn().map_err(|error| unavailable(format!("cannot run wsl.exe: {error}")))
}

/// Stops only this distribution (`wsl.exe --terminate`), never `--shutdown`.
async fn stop(request: &Request, deadline: Instant, cancel: &CancellationToken) -> Result<Value> {
    let name = profile(request)?;
    let distros = list(deadline, Some(cancel)).await?;
    let distro = wsl_parse::find(&distros, name)?;
    wsl_parse::check_targetable(distro)?;
    if !distro.running() {
        return Ok(distro.row());
    }
    run(&["--terminate", name], deadline, Some(cancel)).await?;
    let distros = list(deadline, Some(cancel)).await?;
    Ok(wsl_parse::find(&distros, name)?.row())
}

async fn list(deadline: Instant, cancel: Option<&CancellationToken>) -> Result<Vec<wsl_parse::Distro>> {
    wsl_parse::parse_list_verbose(&run(&["--list", "--verbose"], deadline, cancel).await?)
}

/// `wsl.exe <args>`'s decoded standard output. A child still running at
/// the deadline or on `cancel` is killed (`kill_on_drop`). Only managed
/// operations pass `cancel`, so its presence selects `outcomeUnknown`.
async fn run(args: &[&str], deadline: Instant, cancel: Option<&CancellationToken>) -> Result<String> {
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
    let output = tokio::select! {
        output = child.wait_with_output() => output
            .map_err(|error| unavailable(format!("wsl.exe {} failed: {error}", args.join(" "))))?,
        _ = tokio::time::sleep_until(deadline) => return Err(interrupted(cancel.is_some(), "deadline exceeded")),
        _ = cancelled => return Err(interrupted(true, "cancelled")),
    };
    if !output.status.success() {
        // wsl.exe may write its message to either stream, in either encoding.
        let message = [&output.stderr, &output.stdout]
            .into_iter()
            .map(|bytes| wsl_parse::decode(bytes).unwrap_or_else(|_| String::from_utf8_lossy(bytes).replace('\0', "")))
            .find(|text| !text.trim().is_empty())
            .unwrap_or_default();
        let message: String = message.trim().chars().take(DETAIL_CHARS).collect();
        return Err(unavailable(format!(
            "wsl.exe {} exited with {}: {message}",
            args.join(" "),
            output.status
        )));
    }
    wsl_parse::decode(&output.stdout)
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
