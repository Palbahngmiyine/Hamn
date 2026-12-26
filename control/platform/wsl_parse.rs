//! The pure decisions of the Windows backend (Requirement 5): decoding and
//! parsing `wsl.exe` output (5.5), the distribution lookup (5.2), the
//! refusals (5.1, 5.4) and the Docker endpoint (5.7). Compiled and tested on
//! every OS; `windows.rs` only runs `wsl.exe` and calls these.
// Outside Windows only the tests call these functions.
#![cfg_attr(not(windows), allow(dead_code))]

use super::policy::Platform;
use crate::model::{Failure, Request, Result};
use serde_json::{Value, json};
use std::ffi::OsStr;

/// The most characters of raw output a `coreProtocol` failure quotes.
const QUOTE_CHARS: usize = 120;

/// One row of `wsl.exe --list --verbose`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Distro {
    /// As WSL printed it, inner spaces kept.
    pub name: String,
    /// As WSL printed it, such as `Running` or `Stopped`.
    pub state: String,
    /// The WSL version, 1 or 2.
    pub version: u8,
    /// Marked `*`: the distribution `wsl.exe` runs without `--distribution`.
    pub default: bool,
}

impl Distro {
    /// Hamn targets WSL 2 distributions only (Requirement 5.1).
    pub fn targetable(&self) -> bool {
        self.version == 2
    }

    pub fn running(&self) -> bool {
        self.state == "Running"
    }

    pub fn stopped(&self) -> bool {
        self.state == "Stopped"
    }

    /// The `vm list` and `vm status` row: the TUI's Hamn row (`name`,
    /// `state`, lowercase as on macOS) plus what only WSL has.
    pub fn row(&self) -> Value {
        json!({
            "name": self.name,
            "state": self.state.to_lowercase(),
            "platform": Platform::Wsl.name(),
            "wslVersion": self.version,
            "default": self.default,
            "targetable": self.targetable(),
        })
    }
}

/// `wsl.exe` output as text. A leading `FF FE` or any NUL byte means
/// UTF-16LE (UTF-8 text holds no NUL; UTF-16LE of ASCII text holds one in
/// every other byte); otherwise UTF-8, with or without its BOM. Anything
/// else is `coreProtocol` quoting the start of the raw output.
pub fn decode(bytes: &[u8]) -> Result<String> {
    if let Some(units) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return utf16le(units, bytes);
    }
    if bytes.contains(&0) {
        return utf16le(bytes, bytes);
    }
    let text = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    String::from_utf8(text.to_vec())
        .map_err(|_| protocol("output is neither UTF-16LE nor UTF-8", &String::from_utf8_lossy(bytes)))
}

fn utf16le(units: &[u8], raw: &[u8]) -> Result<String> {
    let quoted = || String::from_utf8_lossy(raw).replace('\0', "");
    if units.len() % 2 != 0 {
        return Err(protocol("UTF-16LE output has an odd number of bytes", &quoted()));
    }
    let units: Vec<u16> = units
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    String::from_utf16(&units).map_err(|_| protocol("UTF-16LE output is not valid UTF-16", &quoted()))
}

/// The distributions of `wsl.exe --list --verbose` text, in its order.
///
/// The first non-blank line must be the column header `NAME STATE
/// VERSION`, so truncated output is not read as an empty list.
/// Each other line is an optional `*`, then NAME, STATE and VERSION. It is
/// read from the right: VERSION is the last word and STATE the one before
/// it (WSL prints each state as one English word), so a NAME with spaces is
/// kept: no Microsoft WSL page rules spaces out, although WSL's own
/// validation does. A row without all three columns, or with a version
/// other than 1 or 2, is `coreProtocol`.
pub fn parse_list_verbose(text: &str) -> Result<Vec<Distro>> {
    let mut lines = text
        .lines()
        .map(|line| line.trim_end_matches(['\r', '\0']))
        .filter(|line| !line.trim().is_empty());
    match lines.next() {
        None => return Err(protocol("list printed no header", text)),
        Some(header) if !is_header(header) => return Err(protocol("list printed no header", header)),
        Some(_) => {}
    }
    lines.map(parse_row).collect()
}

/// WSL prints the header from unlocalized constants (`WSL_LIST_HEADER_*`).
fn is_header(line: &str) -> bool {
    line.split_whitespace().eq(["NAME", "STATE", "VERSION"])
}

/// What `vm list` is when `wsl.exe --list --verbose` exited non-zero with
/// `verbose`, given `quiet`: the decoded output of a successful `wsl.exe
/// --list --all --quiet`, or why it failed.
///
/// With no distribution registered, `--verbose` fails with
/// `WSL_E_DEFAULT_DISTRO_NOT_FOUND` and only a localized sentence, while
/// `--quiet` skips that check and prints nothing (microsoft/WSL
/// `src/windows/common/WslClient.cpp` at f753835, `ListDistributionsHelper`:
/// the throw at line 717 for `--verbose`, the one at line 786 only under
/// `if (!options.quiet)`; both after `EnumerateDistributions`, so a service
/// failure fails both lists). So only an empty successful quiet list makes
/// `[]`; a name, or a failed quiet list, keeps `verbose`.
pub fn list_after_failure(verbose: Failure, quiet: Result<String>) -> Result<Vec<Distro>> {
    match quiet {
        Ok(text) if text.lines().all(|line| line.trim_matches(['\r', '\0', ' ', '\t']).is_empty()) => Ok(Vec::new()),
        _ => Err(verbose),
    }
}

/// `vm list`'s two `wsl.exe` runs.
pub const LIST_VERBOSE: &[&str] = &["--list", "--verbose"];
pub const LIST_QUIET: &[&str] = &["--list", "--all", "--quiet"];

/// The registered distributions: `--list --verbose`, and after its non-zero
/// exit `--list --all --quiet` (`list_after_failure`). `run` runs
/// `wsl.exe <args>` and returns its exit status and output, or a failure
/// when it could not run it or was interrupted (`windows::output`);
/// `exit_failure` describes a non-zero exit. A deadline or cancel during
/// either run is reported as such; a quiet list that cannot be run keeps
/// the verbose failure, like one that fails.
pub async fn list<F, Fut>(
    mut run: F,
    exit_failure: impl Fn(&[&str], &std::process::Output) -> Failure,
) -> Result<Vec<Distro>>
where
    F: FnMut(&'static [&'static str]) -> Fut,
    Fut: std::future::Future<Output = Result<std::process::Output>>,
{
    let verbose = run(LIST_VERBOSE).await?;
    if verbose.status.success() {
        return parse_list_verbose(&decode(&verbose.stdout)?);
    }
    let failure = exit_failure(LIST_VERBOSE, &verbose);
    let quiet = match run(LIST_QUIET).await {
        Ok(quiet) if quiet.status.success() => decode(&quiet.stdout),
        Ok(quiet) => Err(exit_failure(LIST_QUIET, &quiet)),
        Err(error) if interrupted(&error) => return Err(error),
        Err(error) => Err(error),
    };
    list_after_failure(failure, quiet)
}

/// Turns the distribution off, and gives its row. It is looked at now, since its
/// services can have turned it on while they were told to stop. What the row
/// says is what the last list said.
pub async fn stop<L: Future<Output = Result<Vec<Distro>>>>(
    name: &str,
    list: impl Fn() -> L,
    terminate: impl Future<Output = Result<()>>,
) -> Result<Value> {
    let distros = list().await?;
    let distro = find(&distros, name)?;
    if distro.stopped() {
        return Ok(distro.row());
    }
    terminate.await?;
    Ok(find(&list().await?, name)?.row())
}

/// Whether `run` stopped at the deadline or on cancel (`windows::interrupted`)
/// rather than failing to run `wsl.exe`.
fn interrupted(failure: &Failure) -> bool {
    matches!(failure.code.as_str(), "timeout" | "cancelled" | "outcomeUnknown")
}

fn parse_row(line: &str) -> Result<Distro> {
    let malformed = || protocol("list row lacks NAME, STATE and VERSION", line);
    let (default, rest) = match line.strip_prefix('*') {
        Some(rest) => (true, rest),
        None => (false, line),
    };
    let (rest, version) = rest.trim().rsplit_once(char::is_whitespace).ok_or_else(malformed)?;
    let (name, state) = rest.trim_end().rsplit_once(char::is_whitespace).ok_or_else(malformed)?;
    let name = name.trim();
    let version = version.parse::<u8>().map_err(|_| malformed())?;
    if name.is_empty() || !matches!(version, 1 | 2) {
        return Err(malformed());
    }
    Ok(Distro { name: name.into(), state: state.into(), version, default })
}

/// The distribution named `name` ignoring ASCII case, as WSL compares
/// names (WSL accepts only ASCII letters, digits, `.`, `_` and `-`), or
/// `profileUnavailable`.
pub fn find<'a>(distros: &'a [Distro], name: &str) -> Result<&'a Distro> {
    distros.iter().find(|distro| distro.name.eq_ignore_ascii_case(name)).ok_or_else(|| {
        Failure::new(
            "profileUnavailable",
            format!("no WSL distribution is named {name}; list them with: hamn --headless vm list"),
        )
    })
}

/// `invalidRequest` for a WSL 1 distribution, which `vm start` and
/// `vm stop` do not target.
pub fn check_targetable(distro: &Distro) -> Result<()> {
    if distro.targetable() {
        return Ok(());
    }
    Err(Failure::new(
        "invalidRequest",
        format!(
            "{} is a WSL 1 distribution and Hamn targets only WSL 2; convert it with: wsl --set-version {} 2",
            distro.name, distro.name
        ),
    ))
}

/// `invalidRequest` when `vm start` carries VM resources (Requirement 5.4):
/// WSL 2 has one resource limit for every distribution, in `.wslconfig`.
pub fn check_start(request: &Request) -> Result<()> {
    if request.cpu.is_none() && request.memory.is_none() && request.disk.is_none() {
        return Ok(());
    }
    Err(Failure::new(
        "invalidRequest",
        "--cpu, --memory and --disk do not apply to a WSL distribution: WSL 2 sets one limit for all distributions in %UserProfile%\\.wslconfig",
    ))
}

/// How long the holder's `sleep` runs, in seconds: the largest 32-bit
/// signed integer, which POSIX `sleep` and busybox accept (GNU `infinity`
/// is not portable).
const HOLDER_SECONDS: &str = "2147483647";

/// `vm start`'s probe: `wsl.exe` arguments that run `sleep 0` in `name`.
/// `--exec` runs the file without a shell, found on the distribution's PATH
/// with `execvpe` (microsoft/WSL f753835 `src/linux/init/init.cpp:777,881`),
/// so a zero exit means that `sleep` runs there; the run also starts the
/// distribution.
pub fn probe_args(name: &str) -> [&str; 5] {
    ["--distribution", name, "--exec", "sleep", "0"]
}

/// `vm start`'s holder: `wsl.exe` arguments that run that same `sleep` in
/// `name` for `HOLDER_SECONDS`, keeping one instance of it open. Nothing in
/// the distribution interprets a script.
pub fn holder_args(name: &str) -> [&str; 5] {
    ["--distribution", name, "--exec", "sleep", HOLDER_SECONDS]
}

/// Whether the probe's exit admits the start of `name`. A non-zero exit is
/// `platformUnavailable` quoting what `wsl.exe` printed (the first
/// non-blank stream, stderr first, at most `DETAIL_CHARS` characters);
/// output that cannot be decoded is `coreProtocol` (Requirement 5.5).
pub fn probe_result(name: &str, output: &std::process::Output) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    let mut printed = String::new();
    for bytes in [&output.stderr, &output.stdout] {
        let text = decode(bytes)?;
        if printed.trim().is_empty() {
            printed = text;
        }
    }
    let printed: String = printed.trim().chars().take(DETAIL_CHARS).collect();
    Err(unavailable(format!(
        "wsl.exe {} exited with {}: {printed}",
        probe_args(name).join(" "),
        output.status
    )))
}

/// One poll of `vm start` for `name`, given the list read last and then the
/// holder's exit status (`None` while it runs): `Ok(None)` keeps polling,
/// `Ok(Some(row))` is success. An exited holder fails even when the list
/// shows `Running`, since that may be its own instance before WSL notices;
/// so the caller must sample the holder after the list. Success is only
/// ever judged here: a holder that ends after it is not seen.
pub fn start_step(name: &str, distros: &[Distro], holder: Option<std::process::ExitStatus>) -> Result<Option<Value>> {
    if let Some(status) = holder {
        return Err(holder_exited(name, status));
    }
    let distro = find(distros, name)?;
    Ok(distro.running().then(|| distro.row()))
}

/// What `vm start` of `name` reports when the deadline or `cancel`
/// (`interruption`) arrives while it waits, given the holder's exit status
/// then (`None` while it runs): an exited holder is the known cause and is
/// reported as `start_step` would, else the interruption as it was.
pub fn start_interrupted(name: &str, holder: Option<std::process::ExitStatus>, interruption: Failure) -> Failure {
    match holder {
        Some(status) => holder_exited(name, status),
        None => interruption,
    }
}

/// One poll of `vm start`: `list` reads the distributions, then `holder`
/// samples the holder's exit status (`try_wait`, `None` while it runs), and
/// `start_step` decides. The holder is sampled after the list, so a
/// `Running` the list shows is judged against a status no older than it.
///
/// A list that fails (a deadline or cancel included) while the holder has
/// already exited is reported as the holder's exit, as `start_interrupted`
/// does; otherwise the list's own failure stands, also when the holder
/// cannot be checked.
pub async fn start_poll<L, H>(name: &str, list: L, holder: H) -> Result<Option<Value>>
where
    L: std::future::Future<Output = Result<Vec<Distro>>>,
    H: FnOnce() -> std::io::Result<Option<std::process::ExitStatus>>,
{
    let listed = list.await;
    let exit = holder();
    match (listed, exit) {
        (Ok(distros), Ok(exit)) => start_step(name, &distros, exit),
        (Ok(_), Err(error)) => Err(unavailable(format!("cannot check the wsl.exe holding {name} open: {error}"))),
        (Err(failure), Ok(exit)) => Err(start_interrupted(name, exit, failure)),
        (Err(failure), Err(_)) => Err(failure),
    }
}

/// The most bytes of each of `wsl.exe`'s output streams that is kept. A
/// list of hundreds of distributions or any message it prints is a few
/// kilobytes; 1 MiB leaves it room and bounds Hamn's memory.
pub const OUTPUT_LIMIT: usize = 1 << 20;

/// Both streams of a `wsl.exe` run, each read to its end. A stream that
/// goes past `limit` bytes fails the run with `platformUnavailable` naming
/// the limit and the bytes read, without reading on; the other stream is
/// dropped with it, so the caller can end the child.
pub async fn collect_output<O, E>(stdout: O, stderr: E, limit: usize) -> Result<(Vec<u8>, Vec<u8>)>
where
    O: tokio::io::AsyncRead + Unpin,
    E: tokio::io::AsyncRead + Unpin,
{
    tokio::try_join!(read_bounded("standard output", stdout, limit), read_bounded("standard error", stderr, limit))
}

async fn read_bounded<R: tokio::io::AsyncRead + Unpin>(stream: &str, mut reader: R, limit: usize) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let read = reader
            .read(&mut chunk)
            .await
            .map_err(|error| unavailable(format!("cannot read wsl.exe {stream}: {error}")))?;
        if read == 0 {
            return Ok(bytes);
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > limit {
            return Err(unavailable(format!(
                "wsl.exe {stream} is longer than the {limit}-byte limit ({} bytes read)",
                bytes.len()
            )));
        }
    }
}

/// `wsl.exe`'s command: `program` with `args`, asked for UTF-8 output.
/// `WSL_UTF8=1` makes `wsl.exe` set its CRT encoding to `_O_U8TEXT` rather
/// than `_O_U16TEXT` (microsoft/WSL f753835
/// `src/windows/common/WslClient.cpp:1865-1872`), so text with no ASCII
/// byte, such as a Korean message, has no NUL for `decode` to find. A
/// `wsl.exe` that predates the variable still prints UTF-16LE, which
/// `decode` reads as before.
pub fn wsl_command(program: impl AsRef<OsStr>, args: &[&str]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command.args(args).env("WSL_UTF8", "1");
    command
}

/// `platformUnavailable` for a `wsl.exe <args>` that exited non-zero.
pub fn exit_failure(args: &[&str], output: &std::process::Output) -> Failure {
    // wsl.exe may write its message to either stream, in either encoding.
    let message = [&output.stderr, &output.stdout]
        .into_iter()
        .map(|bytes| decode(bytes).unwrap_or_else(|_| String::from_utf8_lossy(bytes).replace('\0', "")))
        .find(|text| !text.trim().is_empty())
        .unwrap_or_default();
    let message: String = message.trim().chars().take(DETAIL_CHARS).collect();
    unavailable(format!("wsl.exe {} exited with {}: {message}", args.join(" "), output.status))
}

fn holder_exited(name: &str, status: std::process::ExitStatus) -> Failure {
    unavailable(format!(
        "the wsl.exe holding {name} open exited ({status}); run wsl --distribution {name} to see WSL's own message"
    ))
}

/// The most characters of `wsl.exe`'s own message a failure quotes.
pub const DETAIL_CHARS: usize = 300;

/// Requirement 5.6: `wsl.exe` missing or failing, with what a person can do.
pub fn unavailable(problem: String) -> Failure {
    Failure::new(
        "platformUnavailable",
        format!("{problem}. Check that WSL works with: wsl --status (install it with: wsl --install)"),
    )
}

/// `DOCKER_HOST` when set and non-empty, else the default named pipe
/// (Requirement 5.7). A non-UTF-8 value is refused, not replaced.
pub fn docker_endpoint(docker_host: Option<&OsStr>) -> Result<String> {
    super::host_endpoint(Platform::Wsl, docker_host)
}

fn protocol(problem: &str, raw: &str) -> Failure {
    let quoted: String = raw.chars().take(QUOTE_CHARS).collect();
    Failure::new("coreProtocol", format!("wsl.exe {problem}: {quoted:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = "  NAME      STATE           VERSION\r\n* Ubuntu    Running         2\r\n  Debian    Stopped         2\r\n";

    fn utf16le(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn decodes_utf16le_with_bom() {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(utf16le(LIST));
        assert_eq!(decode(&bytes).unwrap(), LIST);
    }

    #[test]
    fn decodes_utf16le_without_bom() {
        assert_eq!(decode(&utf16le(LIST)).unwrap(), LIST);
    }

    #[test]
    fn decodes_utf8() {
        assert_eq!(decode(LIST.as_bytes()).unwrap(), LIST);
    }

    #[test]
    fn rejects_odd_length_utf16() {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(utf16le(LIST));
        bytes.push(b'x');
        assert_eq!(decode(&bytes).unwrap_err().code, "coreProtocol");
    }

    #[test]
    fn parses_verbose_list_with_default_marker() {
        let distros = parse_list_verbose(
            "  NAME      STATE           VERSION\n* Ubuntu    Running         2\n  Debian    Stopped         2\n",
        )
        .unwrap();
        assert_eq!(distros.len(), 2);
        let ubuntu = &distros[0];
        assert_eq!(ubuntu.name, "Ubuntu");
        assert!(ubuntu.default);
        assert_eq!(ubuntu.state, "Running");
        assert_eq!(ubuntu.version, 2);
        assert_eq!(distros[1].name, "Debian");
        assert!(!distros[1].default);
        assert_eq!(distros[1].state, "Stopped");
    }

    /// Decision (T4): no learn.microsoft.com WSL page states a naming rule,
    /// so a name with spaces cannot be ruled out; it is kept, not rejected.
    #[test]
    fn parses_names_with_spaces_is_rejected_or_kept() {
        let distros = parse_list_verbose(
            "  NAME           STATE           VERSION\n  Arch  Linux    Stopped         2\n* Ubuntu         Running         2\n",
        )
        .unwrap();
        assert_eq!(distros[0].name, "Arch  Linux");
        assert_eq!(distros[0].state, "Stopped");
        assert_eq!(distros[1].name, "Ubuntu");
        assert!(distros[1].default);
    }

    #[test]
    fn marks_wsl1_distros_as_not_targetable() {
        let distros = parse_list_verbose(
            "  NAME      STATE           VERSION\n  Legacy    Stopped         1\n",
        )
        .unwrap();
        assert_eq!(distros[0].version, 1);
        assert!(!distros[0].targetable());
    }

    #[test]
    fn empty_list_is_empty() {
        assert!(parse_list_verbose("  NAME      STATE           VERSION\n").unwrap().is_empty());
    }

    #[test]
    fn truncated_row_is_protocol_error() {
        let error = parse_list_verbose("  NAME      STATE           VERSION\n* Ubuntu\n").unwrap_err();
        assert_eq!(error.code, "coreProtocol");
    }

    #[test]
    fn start_with_resources_is_refused() {
        let request = Request {
            words: vec!["vm".into(), "start".into()],
            profile: Some("Ubuntu".into()),
            yes: true,
            cpu: Some(2),
            ..Default::default()
        };
        let error = check_start(&request).unwrap_err();
        assert_eq!(error.code, "invalidRequest");
        assert!(error.message.contains(".wslconfig"), "{}", error.message);
    }

    // Beyond the acceptance tests: the other branches of each decision.

    #[test]
    fn decodes_utf8_with_bom() {
        let mut bytes = b"\xEF\xBB\xBF".to_vec();
        bytes.extend(LIST.as_bytes());
        assert_eq!(decode(&bytes).unwrap(), LIST);
    }

    #[test]
    fn decodes_empty_output_as_empty_text() {
        assert_eq!(decode(b"").unwrap(), "");
        assert_eq!(decode(&[0xFF, 0xFE]).unwrap(), "");
    }

    #[test]
    fn rejects_invalid_utf8_quoting_the_output() {
        let error = decode(b"NAME \xC3\x28 bad").unwrap_err();
        assert_eq!(error.code, "coreProtocol");
        assert!(error.message.contains("NAME"), "{}", error.message);
    }

    #[test]
    fn rejects_odd_length_utf16_without_bom() {
        let mut bytes = utf16le("NAME");
        bytes.push(b'x');
        assert_eq!(decode(&bytes).unwrap_err().code, "coreProtocol");
    }

    #[test]
    fn rejects_an_unpaired_utf16_surrogate() {
        let mut bytes = vec![0xFF, 0xFE];
        bytes.extend(0xD800u16.to_le_bytes());
        assert_eq!(decode(&bytes).unwrap_err().code, "coreProtocol");
    }

    #[test]
    fn protocol_quote_is_bounded() {
        let long = format!("NAME\n{}", "x".repeat(10_000));
        let message = parse_list_verbose(&long).unwrap_err().message;
        assert!(message.len() < 400, "{} bytes", message.len());
    }

    #[test]
    fn parses_decoded_utf16_output() {
        let distros = parse_list_verbose(&decode(&utf16le(LIST)).unwrap()).unwrap();
        assert_eq!(distros.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(), ["Ubuntu", "Debian"]);
    }

    #[test]
    fn output_without_header_is_protocol_error() {
        assert_eq!(parse_list_verbose("").unwrap_err().code, "coreProtocol");
        assert_eq!(parse_list_verbose(" \r\n\n").unwrap_err().code, "coreProtocol");
    }

    #[test]
    fn row_without_version_or_with_unknown_version_is_protocol_error() {
        for row in ["* Ubuntu    Running", "  Ubuntu    Running    3", "  Ubuntu    Running    x", "*    Running    2"] {
            let text = format!("  NAME      STATE           VERSION\n{row}\n");
            assert_eq!(parse_list_verbose(&text).unwrap_err().code, "coreProtocol", "{row}");
        }
    }

    #[test]
    fn dotted_names_parse_like_any_other() {
        let distros = parse_list_verbose("  NAME            STATE      VERSION\n  Ubuntu-24.04    Stopped    2\n").unwrap();
        assert_eq!(distros[0].name, "Ubuntu-24.04");
    }

    #[test]
    fn find_names_the_missing_distribution() {
        let distros = parse_list_verbose(LIST).unwrap();
        assert_eq!(find(&distros, "Debian").unwrap().name, "Debian");
        assert_eq!(find(&distros, "ubuntu").unwrap().name, "Ubuntu");
        let error = find(&distros, "Fedora").unwrap_err();
        assert_eq!(error.code, "profileUnavailable");
        assert!(error.message.contains("Fedora"), "{}", error.message);
    }

    #[test]
    fn row_has_the_tui_shape_and_wsl_fields() {
        let distros = parse_list_verbose(LIST).unwrap();
        assert_eq!(
            distros[0].row(),
            json!({"name": "Ubuntu", "state": "running", "platform": "windows-wsl",
                "wslVersion": 2, "default": true, "targetable": true})
        );
        assert!(distros[0].running());
        assert!(!distros[1].running());
    }

    #[test]
    fn start_and_stop_refuse_wsl1_distributions() {
        let distros = parse_list_verbose("  NAME      STATE      VERSION\n  Legacy    Stopped    1\n  Debian    Stopped    2\n").unwrap();
        let error = check_targetable(&distros[0]).unwrap_err();
        assert_eq!(error.code, "invalidRequest");
        assert!(error.message.contains("wsl --set-version Legacy 2"), "{}", error.message);
        assert!(check_targetable(&distros[1]).is_ok());
    }

    #[test]
    fn start_without_resources_is_admitted_and_each_resource_is_refused() {
        let plain = Request { words: vec!["vm".into(), "start".into()], ..Default::default() };
        assert!(check_start(&plain).is_ok());
        let memory = Request { memory: Some(4096), ..plain.clone() };
        let disk = Request { disk: Some(64), ..plain.clone() };
        assert_eq!(check_start(&memory).unwrap_err().code, "invalidRequest");
        assert_eq!(check_start(&disk).unwrap_err().code, "invalidRequest");
    }

    #[test]
    fn windows_endpoint_prefers_docker_host_and_ignores_empty() {
        assert_eq!(docker_endpoint(Some(OsStr::new("tcp://127.0.0.1:2375"))).unwrap(), "tcp://127.0.0.1:2375");
        assert_eq!(docker_endpoint(None).unwrap(), "npipe:////./pipe/docker_engine");
        assert_eq!(docker_endpoint(Some(OsStr::new(""))).unwrap(), "npipe:////./pipe/docker_engine");
    }

    #[test]
    fn a_lone_row_is_not_taken_for_the_header() {
        for text in [
            "* Ubuntu    Running         2\n",
            "  Ubuntu    Running         2\n",
            "* Ubuntu\n",
            "  Ubuntu    Running    x\n",
        ] {
            assert_eq!(parse_list_verbose(text).unwrap_err().code, "coreProtocol", "{text}");
        }
    }
    fn verbose_failure() -> Failure {
        Failure::new("platformUnavailable", "wsl.exe --list --verbose exited with exit code: 0xffffffff: localized")
    }

    #[test]
    fn zero_distributions_list_as_empty() {
        for quiet in [String::new(), "\r\n".into(), " \n\r\n".into(), decode(&utf16le("\r\n")).unwrap()] {
            assert_eq!(list_after_failure(verbose_failure(), Ok(quiet.clone())).unwrap(), [], "{quiet:?}");
        }
    }

    #[test]
    fn listed_names_keep_the_verbose_failure() {
        for quiet in ["Ubuntu\r\n", "\r\nUbuntu-24.04", "Arch Linux\n"] {
            let error = list_after_failure(verbose_failure(), Ok(quiet.into())).unwrap_err();
            assert_eq!((error.code, error.message), (verbose_failure().code, verbose_failure().message), "{quiet:?}");
        }
    }

    #[test]
    fn failed_quiet_list_keeps_the_verbose_failure() {
        let quiet = Err(Failure::new("coreProtocol", "quiet output is not text"));
        let error = list_after_failure(verbose_failure(), quiet).unwrap_err();
        assert_eq!((error.code, error.message), (verbose_failure().code, verbose_failure().message));
    }

    fn exited(code: i32, stdout: &[u8]) -> std::process::Output {
        #[cfg(unix)]
        let status = std::os::unix::process::ExitStatusExt::from_raw(code << 8);
        #[cfg(windows)]
        let status = std::os::windows::process::ExitStatusExt::from_raw(code as u32);
        std::process::Output { status, stdout: stdout.to_vec(), stderr: Vec::new() }
    }

    fn exit_failure(args: &[&str], output: &std::process::Output) -> Failure {
        Failure::new("platformUnavailable", format!("wsl.exe {} exited with {}", args.join(" "), output.status))
    }

    /// `list` where `--list --verbose` exits 1 and `--list --all --quiet`
    /// gives `quiet`.
    async fn list_after_verbose_exit(quiet: Result<std::process::Output>) -> Result<Vec<Distro>> {
        let mut quiet = Some(quiet);
        let run = move |args: &'static [&'static str]| {
            let result = if args == LIST_VERBOSE { Ok(exited(1, b"")) } else { quiet.take().expect("quiet list runs once") };
            async move { result }
        };
        list(run, exit_failure).await
    }

    #[tokio::test]
    async fn list_runs_quiet_after_a_failed_verbose_list() {
        assert_eq!(list_after_verbose_exit(Ok(exited(0, b"\r\n"))).await.unwrap(), []);
        let error = list_after_verbose_exit(Ok(exited(0, b"Ubuntu\r\n"))).await.unwrap_err();
        assert_eq!(error.message, exit_failure(LIST_VERBOSE, &exited(1, b"")).message);
    }

    /// Finding 7 of the `ea2bbef` review: a `--list --all --quiet` that
    /// cannot be run replaced the `--list --verbose` failure.
    #[tokio::test]
    async fn unrunnable_quiet_list_keeps_the_verbose_failure() {
        let unrunnable = Failure::new("platformUnavailable", "cannot run wsl.exe: gone");
        let error = list_after_verbose_exit(Err(unrunnable)).await.unwrap_err();
        let verbose = exit_failure(LIST_VERBOSE, &exited(1, b""));
        assert_eq!((error.code, error.message), (verbose.code, verbose.message));
    }

    #[tokio::test]
    async fn interrupted_quiet_list_is_reported_as_such() {
        for code in ["timeout", "cancelled", "outcomeUnknown"] {
            let error = list_after_verbose_exit(Err(Failure::new(code, "wsl.exe deadline exceeded"))).await.unwrap_err();
            assert_eq!(error.code, code);
        }
    }

    /// `validate` itself, on the platform whose profiles are WSL names.
    #[cfg(windows)]
    #[test]
    fn windows_requests_accept_dotted_distribution_names() {
        use clap::Parser;
        for words in [&["vm", "status"][..], &["vm", "start", "--yes"], &["vm", "stop", "--yes"]] {
            let mut arguments = vec!["hamn", "--headless"];
            arguments.extend(words);
            arguments.extend(["--profile", "Ubuntu-24.04"]);
            let request = Request::try_parse_from(arguments.clone()).unwrap();
            assert!(request.validate().is_ok(), "{arguments:?}: {:?}", request.validate());
            let dotdot = arguments.iter().map(|word| if *word == "Ubuntu-24.04" { ".." } else { *word });
            let request = Request::try_parse_from(dotdot).unwrap();
            assert!(request.validate().is_err(), "{words:?} with ..");
        }
    }

    // T4 redesign (design.md C5, D-6): the host-side holder.

    const DOTTED: &str = "Ubuntu-24.04";

    fn dotted(state: &str) -> Vec<Distro> {
        parse_list_verbose(&format!("  NAME            STATE      VERSION\n* {DOTTED}    {state}    2\n")).unwrap()
    }

    #[test]
    fn holder_runs_sleep_directly_without_a_shell() {
        let args = holder_args(DOTTED);
        assert_eq!(args, ["--distribution", "Ubuntu-24.04", "--exec", "sleep", "2147483647"]);
        assert!(!args.iter().any(|arg| *arg == "/bin/sh" || *arg == "-c"), "{args:?}");
    }

    #[test]
    fn probe_runs_sleep_zero_directly() {
        assert_eq!(probe_args(DOTTED), ["--distribution", "Ubuntu-24.04", "--exec", "sleep", "0"]);
    }

    #[test]
    fn failed_probe_quotes_wsl_output() {
        let mut said = vec![0xFF, 0xFE];
        said.extend(utf16le("execvpe(sleep) failed: No such file or directory\r\n"));
        let error = probe_result(DOTTED, &exited(1, &said)).unwrap_err();
        assert_eq!(error.code, "platformUnavailable");
        assert!(error.message.contains(DOTTED), "{}", error.message);
        assert!(error.message.contains("execvpe(sleep) failed: No such file or directory"), "{}", error.message);
        // The quote is bounded.
        let long = utf16le(&"x".repeat(10_000));
        let error = probe_result(DOTTED, &exited(1, &long)).unwrap_err();
        assert_eq!(error.code, "platformUnavailable");
        assert!(error.message.len() < 1_000, "{} bytes", error.message.len());
        // Output that cannot be decoded.
        let error = probe_result(DOTTED, &exited(1, b"bad \xC3\x28 output")).unwrap_err();
        assert_eq!(error.code, "coreProtocol");
    }

    #[test]
    fn start_keeps_polling_until_running() {
        for state in ["Stopped", "Installing"] {
            assert_eq!(start_step(DOTTED, &dotted(state), None).unwrap(), None, "{state}");
        }
    }

    #[test]
    fn start_succeeds_only_while_the_holder_lives() {
        let distros = dotted("Running");
        assert_eq!(start_step(DOTTED, &distros, None).unwrap(), Some(distros[0].row()));
    }

    #[test]
    fn start_fails_when_the_holder_exited() {
        let status = exited(1, b"").status;
        for state in ["Running", "Stopped"] {
            let error = start_step(DOTTED, &dotted(state), Some(status)).unwrap_err();
            assert_eq!(error.code, "platformUnavailable", "{state}");
            assert!(error.message.contains(DOTTED), "{state}: {}", error.message);
            assert!(error.message.contains(&status.to_string()), "{state}: {}", error.message);
        }
    }

    // Beyond the redesign's acceptance tests: the other branches.

    #[test]
    fn successful_probe_admits_the_start() {
        assert!(probe_result(DOTTED, &exited(0, b"")).is_ok());
    }

    #[test]
    fn start_step_names_a_distribution_that_left_the_list() {
        let error = start_step("Fedora", &dotted("Running"), None).unwrap_err();
        assert_eq!(error.code, "profileUnavailable");
    }

    /// Finding 2 of the `1f1d7b4..a501513` review: a holder that exited
    /// just before the deadline was reported as `outcomeUnknown`, hiding
    /// its exit status.
    #[test]
    fn an_exited_holder_outranks_the_deadline() {
        let status = exited(1, b"").status;
        let deadline = || Failure::new("outcomeUnknown", "wsl.exe deadline exceeded");
        let error = start_interrupted(DOTTED, Some(status), deadline());
        assert_eq!(error.code, "platformUnavailable");
        assert!(error.message.contains(DOTTED), "{}", error.message);
        assert!(error.message.contains(&status.to_string()), "{}", error.message);
        // A holder still running keeps the interruption as it was.
        let error = start_interrupted(DOTTED, None, deadline());
        assert_eq!((error.code, error.message), (deadline().code, deadline().message));
    }

    #[tokio::test]
    async fn a_stop_ends_a_distribution_that_its_services_turned_on() {
        use std::future::ready;
        for (state, asked) in [("Running", true), ("Exporting", true), ("Stopped", false)] {
            let terminated = std::cell::Cell::new(false);
            let list = || ready(Ok(dotted(if terminated.get() { "Stopped" } else { state })));
            let terminate = async {
                terminated.set(true);
                Ok(())
            };
            let row = stop(DOTTED, list, terminate).await.unwrap();
            assert_eq!((row["state"].as_str(), terminated.get()), (Some("stopped"), asked), "{state}");
        }
        // Another program turned it on again: the row does not say that it is off.
        let row = stop(DOTTED, || ready(Ok(dotted("Running"))), ready(Ok(()))).await.unwrap();
        assert_eq!(row["state"], "running");
        let refused = ready(Err(Failure::new("platformUnavailable", "no")));
        assert!(stop(DOTTED, || ready(Ok(dotted("Running"))), refused).await.is_err());
    }

    // The `34fc644` review's three findings.

    /// (a) A list that fails (deadline, cancel or otherwise) while the
    /// holder has already exited is reported as the holder's exit.
    #[tokio::test]
    async fn an_exited_holder_outranks_a_failed_list() {
        let status = exited(1, b"").status;
        for code in ["outcomeUnknown", "cancelled", "timeout", "platformUnavailable"] {
            let list = async move { Err(Failure::new(code, "wsl.exe deadline exceeded")) };
            let error = start_poll(DOTTED, list, || Ok(Some(status))).await.unwrap_err();
            assert_eq!(error.code, "platformUnavailable", "{code}");
            assert!(error.message.contains(DOTTED), "{code}: {}", error.message);
            assert!(error.message.contains(&status.to_string()), "{code}: {}", error.message);
        }
    }

    #[tokio::test]
    async fn a_failed_list_with_a_live_holder_keeps_its_failure() {
        let list = async { Err(Failure::new("outcomeUnknown", "wsl.exe deadline exceeded")) };
        let error = start_poll(DOTTED, list, || Ok(None)).await.unwrap_err();
        assert_eq!((error.code.as_str(), error.message.as_str()), ("outcomeUnknown", "wsl.exe deadline exceeded"));
        // The holder cannot be checked: the list's failure is the cause.
        let list = async { Err(Failure::new("cancelled", "wsl.exe cancelled")) };
        let unreadable = || Err(std::io::Error::other("gone"));
        assert_eq!(start_poll(DOTTED, list, unreadable).await.unwrap_err().code, "cancelled");
    }

    #[tokio::test]
    async fn start_poll_samples_the_holder_after_the_list() {
        let listed = std::cell::Cell::new(false);
        let list = async {
            listed.set(true);
            Ok(dotted("Running"))
        };
        let row = start_poll(DOTTED, list, || {
            assert!(listed.get(), "holder sampled before the list finished");
            Ok(None)
        })
        .await
        .unwrap();
        assert_eq!(row, Some(dotted("Running")[0].row()));
        let unreadable = start_poll(DOTTED, async { Ok(dotted("Running")) }, || Err(std::io::Error::other("gone"))).await;
        assert_eq!(unreadable.unwrap_err().code, "platformUnavailable");
    }

    /// (b) A stream longer than the limit fails the run, quoting both.
    #[tokio::test]
    async fn output_over_the_limit_is_platform_unavailable() {
        let big = vec![b'x'; 100];
        let error = collect_output(&big[..], &b""[..], 64).await.unwrap_err();
        assert_eq!(error.code, "platformUnavailable");
        assert!(error.message.contains("64") && error.message.contains("100"), "{}", error.message);
        let error = collect_output(&b""[..], &big[..], 64).await.unwrap_err();
        assert_eq!(error.code, "platformUnavailable");
    }

    #[tokio::test]
    async fn output_up_to_the_limit_is_kept() {
        let exact = vec![b'x'; 64];
        let (out, err) = collect_output(&exact[..], &b"err"[..], 64).await.unwrap();
        assert_eq!((out, err), (exact, b"err".to_vec()));
    }

    /// A child that never stops writing is read only up to the limit.
    #[tokio::test]
    async fn an_endless_stream_stops_at_the_limit() {
        let endless = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            collect_output(tokio::io::repeat(b'x'), tokio::io::empty(), 4096),
        )
        .await
        .expect("reading did not stop");
        assert_eq!(endless.unwrap_err().code, "platformUnavailable");
        let (_keep, quiet) = tokio::io::duplex(8);
        let both = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            collect_output(quiet, tokio::io::repeat(b'x'), 4096),
        )
        .await
        .expect("reading did not stop while stdout was silent");
        assert_eq!(both.unwrap_err().code, "platformUnavailable");
    }

    #[test]
    fn the_limit_is_far_above_a_list() {
        assert!(OUTPUT_LIMIT >= 1 << 20, "{OUTPUT_LIMIT}");
    }

    /// (c) Every `wsl.exe` run asks for UTF-8 output (`WSL_UTF8=1`), seen
    /// by the child itself.
    #[cfg(unix)]
    #[tokio::test]
    async fn wsl_is_asked_for_utf8_output() {
        let command = wsl_command("/bin/sh", &["-c", "printf %s \"$WSL_UTF8\""]).output().await.unwrap();
        assert_eq!(String::from_utf8_lossy(&command.stdout), "1");
        assert_eq!(wsl_command("wsl.exe", &["--list"]).as_std().get_program(), "wsl.exe");
    }

    #[test]
    fn decodes_korean_utf8_that_holds_no_nul() {
        let text = "배포판을 찾을 수 없습니다.\r\n";
        assert_eq!(decode(text.as_bytes()).unwrap(), text);
    }

    #[test]
    fn transitional_states_are_neither_running_nor_stopped() {
        let distros = parse_list_verbose("  NAME      STATE           VERSION\n  Ubuntu    Exporting       2\n").unwrap();
        assert!(!distros[0].running());
        assert!(!distros[0].stopped());
        assert_eq!(distros[0].row()["state"], "exporting");
    }
}
