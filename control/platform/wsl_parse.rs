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

/// Docker's own default on Windows (bollard `DEFAULT_NAMED_PIPE`).
const DEFAULT_DOCKER_HOST: &str = "npipe:////./pipe/docker_engine";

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

/// Whether `run` stopped at the deadline or on cancel (`windows::interrupted`)
/// rather than failing to run `wsl.exe`.
fn interrupted(failure: &Failure) -> bool {
    matches!(failure.code.as_str(), "timeout" | "cancelled" | "outcomeUnknown")
}

/// The line `vm start`'s holder prints inside the distribution once its
/// `sleep` is running.
pub const HOLDER_READY: &str = "hamn-holding";

/// The `/bin/sh -c` script of `vm start`'s holder, with shell builtins only
/// apart from `sleep`. `/bin/sh` (which WSL's own init uses for `[boot]
/// command`) runs the first executable `sleep` file in the distribution's
/// PATH, so a distribution without `/bin/sleep` (NixOS-WSL) works too. It
/// runs that file by its path, never a `sleep` the shell runs itself (a
/// ksh93 builtin), whose process never becomes `sleep`.
///
/// The marker proves that file's `sleep` runs and no `exec` that could
/// fail is left: the shell starts it in the background and prints the
/// marker only once `/proc/<pid>/stat` shows the child as a live `sleep`
/// and `/proc/<pid>/exe` is that file (`test -ef`, which dash, bash and
/// busybox ash have; POSIX added it only in 2024). If the file is a script,
/// comm is `sleep` from the script's start while `exe` is its `#!`
/// interpreter, and the script's own `exec` may still fail, so the marker
/// waits until `exe` is neither (exit 124 if no `#!` interpreter can be
/// read). A `sleep` that cannot `exec` ends or turns zombie and the shell
/// exits 126; no `sleep` on PATH, 127; a child that never gets there within
/// the bounded number of reads, 125. Then the shell sends its own output to
/// `/dev/null`, so nothing is written to the pipe after Hamn stops reading
/// it, and waits for `sleep`.
///
/// A HUP, INT or TERM ends the shell (129, 130, 143) at any point, and its
/// exit kills the last background child (`$!`, set as soon as it is
/// forked), so `sleep` does not outlive the holder; a SIGKILL to the shell
/// cannot be trapped. The variables the script uses are emptied first, so
/// none comes from the environment.
///
/// The script holds no `"` or `\`: `wsl.exe` splits its `--exec` command
/// line with `CommandLineToArgvW` (microsoft/WSL `WslClient.cpp`), where
/// those two are the only special characters inside a quoted argument. So
/// expansions are unquoted: `set -f` stops globbing and `IFS=:` splits
/// only where a path cannot hold a separator.
pub fn holder_script() -> String {
    [
        "pid= tries= comm= state= dir= sleep= interp= arg=",
        "hamn_stop() { case $! in 0|*[!0-9]*) ;; ?*) kill $! 2>/dev/null ;; esac; }",
        "trap hamn_stop EXIT",
        "trap 'exit 129' HUP",
        "trap 'exit 130' INT",
        "trap 'exit 143' TERM",
        "set -f",
        "IFS=:",
        "for dir in $PATH; do",
        "  case $dir in /*) [ -f $dir/sleep ] && [ -x $dir/sleep ] && sleep=$dir/sleep && break ;; esac",
        "done",
        "case $sleep in '') exit 127 ;; esac",
        "$sleep 2147483647 </dev/null >/dev/null 2>&1 &",
        "pid=$!",
        "tries=0",
        "while :; do",
        "  IFS=' ' read -r _ comm state _ 2>/dev/null </proc/$pid/stat || exit 126",
        "  case $state in Z|X) exit 126 ;; esac",
        "  case $comm in '(sleep)')",
        "    [ /proc/$pid/exe -ef $sleep ] && break",
        "    case $interp in '')",
        "      IFS=' ' read -r interp arg _ 2>/dev/null <$sleep",
        "      case $interp in '#!') interp=$arg ;; '#!'*) interp=${interp#'#!'} ;; *) interp= ;; esac",
        "      case $interp in /*) ;; *) exit 124 ;; esac ;;",
        "    esac",
        "    [ /proc/$pid/exe -ef $interp ] || break ;;",
        "  esac",
        "  tries=$((tries + 1))",
        "  [ $tries -lt 100000 ] || exit 125",
        "done",
        &format!("echo {HOLDER_READY}"),
        "exec </dev/null >/dev/null 2>&1",
        "wait $pid",
    ]
    .join("\n")
}

/// Whether the holder's output so far holds the marker as a whole line,
/// ended by a newline, whether WSL relayed it as UTF-8 or UTF-16LE. Output
/// read so far may end inside a character or a line, so a decoding failure
/// here only means "not yet"; the caller decodes the final output itself.
pub fn holder_ready(output: &[u8]) -> bool {
    let text = decode(output).ok().or_else(|| {
        // A read may stop inside a UTF-16 code unit: drop the odd byte.
        let even = &output[..output.len() - output.len() % 2];
        decode(even).ok()
    });
    text.is_some_and(|text| {
        // Only lines a newline ended: the rest may still grow.
        let complete = text.rsplit_once('\n').map_or("", |(complete, _)| complete);
        complete.lines().any(|line| line.trim_end_matches(['\r', '\0']) == HOLDER_READY)
    })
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

/// `vm start`'s probe: `wsl.exe` arguments that run the distribution's
/// `sleep 0` without a shell.
pub fn probe_args(_name: &str) -> [&str; 5] {
    unimplemented!("probe_args")
}

/// `vm start`'s holder: `wsl.exe` arguments that run the distribution's
/// `sleep` without a shell.
pub fn holder_args(_name: &str) -> [&str; 5] {
    unimplemented!("holder_args")
}

/// Whether the probe of `name` admits the start.
pub fn probe_result(_name: &str, _output: &std::process::Output) -> Result<()> {
    unimplemented!("probe_result")
}

/// One poll of `vm start`: keep polling, succeed with a row, or fail.
pub fn start_step(_name: &str, _distros: &[Distro], _holder: Option<std::process::ExitStatus>) -> Result<Option<Value>> {
    unimplemented!("start_step")
}

/// `DOCKER_HOST` when set and non-empty, else the default named pipe
/// (Requirement 5.7). A non-UTF-8 value is refused, not replaced.
pub fn docker_endpoint(docker_host: Option<&OsStr>) -> Result<String> {
    match docker_host {
        None => Ok(DEFAULT_DOCKER_HOST.to_owned()),
        Some(value) if value.is_empty() => Ok(DEFAULT_DOCKER_HOST.to_owned()),
        Some(value) => value
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| Failure::new("invalidRequest", "DOCKER_HOST is not valid UTF-8")),
    }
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

    #[test]
    fn holder_ready_needs_the_whole_marker_line_in_either_encoding() {
        assert!(holder_ready(b"hamn-holding\n"));
        assert!(holder_ready(&utf16le("hamn-holding\r\n")));
        let mut split = utf16le("hamn-holding\n");
        split.push(b'x');
        assert!(holder_ready(&split));
        assert!(!holder_ready(b""));
        assert!(!holder_ready(b"hamn-hold"));
        // A read that stops right after the marker's text is not yet a line.
        assert!(!holder_ready(b"hamn-holding"));
        assert!(!holder_ready(b"hamn-holding-error"));
        assert!(!holder_ready(b"hamn-holding-error\n"));
        assert!(holder_ready(b"notice\nhamn-holding\n"));
        assert!(!holder_ready(b"sh: sleep: not found\n"));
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

    /// The holder script with `line` put just before (or just after) the
    /// one line that starts `sleep` in the background, so a test can signal
    /// the holder at that point.
    #[cfg(unix)]
    fn holder_script_with(line: &str, after_background: bool) -> String {
        let script = holder_script();
        let lines: Vec<&str> = script.lines().collect();
        let at: Vec<usize> = (0..lines.len()).filter(|&i| lines[i].trim_end().ends_with(" &")).collect();
        assert_eq!(at.len(), 1, "{script}");
        let at = at[0] + usize::from(after_background);
        let mut spliced: Vec<&str> = lines[..at].to_vec();
        spliced.push(line);
        spliced.extend(&lines[at..]);
        spliced.join("\n")
    }

    /// Runs `script` with `/bin/sh` in a new process group, PATH `path`
    /// and only the variables in `env`; its exit status and output.
    #[cfg(unix)]
    fn run_sh(script: &str, path: &std::path::Path, env: &[(&str, String)]) -> (std::process::ExitStatus, String) {
        use std::io::Read;
        use std::os::unix::process::CommandExt;
        use std::time::{Duration, Instant};
        let mut shell = std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .env_clear()
            .env("PATH", path)
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .unwrap();
        let end = Instant::now() + Duration::from_secs(30);
        let status = loop {
            if let Some(status) = shell.try_wait().unwrap() {
                break status;
            }
            if Instant::now() >= end {
                let _ = shell.kill();
                let _ = shell.wait();
                panic!("holder still running after 30 s");
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let mut output = String::new();
        shell.stdout.take().unwrap().read_to_string(&mut output).unwrap();
        (status, output)
    }

    /// A fresh directory for one test; the caller removes it.
    #[cfg(unix)]
    fn test_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hamn-holder-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Finding 1 of the `ea2bbef` review: the holder's EXIT trap killed the
    /// process an inherited `pid` variable named. Here no `sleep` is found,
    /// so the holder ends before starting anything; the victim, this test's
    /// own child, must not get its TERM (it would exit 9).
    #[cfg(unix)]
    #[test]
    fn holder_ignores_inherited_variables() {
        let dir = test_dir("inherited");
        let mut victim = std::process::Command::new("/bin/sh")
            .args(["-c", "trap 'exit 9' TERM; read -r line; exit 0"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let env: Vec<(&str, String)> = ["pid", "tries", "comm", "state", "dir", "interp", "arg"]
            .into_iter()
            .map(|name| (name, victim.id().to_string()))
            .chain([("sleep", "/bin/sleep".to_owned())])
            .collect();
        let (status, output) = run_sh(&holder_script(), &dir, &env);
        drop(victim.stdin.take());
        let victim = victim.wait().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(status.code(), Some(127), "no sleep on PATH: {output:?}");
        assert_eq!(victim.code(), Some(0), "the inherited pid was signalled: {victim}");
    }

    /// Finding 4 of the `ea2bbef` review: a TERM or HUP after the traps
    /// are set but before `sleep` starts was ignored and the holder went on.
    #[cfg(unix)]
    #[test]
    fn holder_ends_on_a_signal_before_sleep_starts() {
        for (name, signal) in [("TERM", 15), ("HUP", 1)] {
            let dir = test_dir(&format!("early-{name}"));
            let fake = dir.join("sleep");
            std::fs::write(&fake, "#!/bin/sh\nexit 0\n").unwrap();
            std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
            let script = holder_script_with(&format!("kill -s {name} $$"), false);
            let (status, output) = run_sh(&script, &dir, &[]);
            let _ = std::fs::remove_dir_all(&dir);
            assert!(!output.lines().any(|line| line == HOLDER_READY), "{name}: {output:?}");
            assert_eq!(status.code(), Some(128 + signal), "{name}: {status}");
        }
    }

    #[test]
    fn holder_script_survives_windows_argument_quoting() {
        let script = holder_script();
        assert!(!script.contains(['"', '\\']), "{script}");
        assert!(script.contains(&format!("echo {HOLDER_READY}\n")), "{script}");
    }

    #[cfg(unix)]
    #[test]
    fn holder_script_is_valid_sh() {
        let status = std::process::Command::new("/bin/sh").args(["-n", "-c", &holder_script()]).status().unwrap();
        assert!(status.success());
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

    /// The holder script itself, run by a real shell with a PATH that holds
    /// only a fake `sleep`, so any other external command fails.
    #[cfg(target_os = "linux")]
    mod holder {
        use super::super::{HOLDER_READY, holder_script};
        use super::holder_script_with;
        use std::io::{BufRead, BufReader};
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::process::CommandExt;
        use std::path::PathBuf;
        use std::process::{Child, Command, ExitStatus, Stdio};
        use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
        use std::time::{Duration, Instant};

        const DEADLINE: Duration = Duration::from_secs(30);

        /// The `sleep` on the holder's PATH.
        enum Sleep {
            /// A file with this content; it finds the holder's directory in
            /// `$HAMN_TEST_DIR`.
            Script(&'static str),
            /// A symbolic link to the real `/bin/sleep`.
            Real,
        }

        /// The holder shell, in its own process group, and its own PATH
        /// directory. Dropping it, after a pass or a failure, kills what is
        /// left of the group and removes the directory.
        struct Holder {
            dir: PathBuf,
            child: Child,
            shell: i32,
            lines: Receiver<String>,
            reaped: bool,
        }

        impl Holder {
            fn start(name: &str, sleep: Sleep) -> Holder {
                Holder::start_with(name, sleep, "/bin/sh", &[], &holder_script())
            }

            /// `script` run by `shell` with PATH and `HAMN_TEST_DIR` set to
            /// the holder's directory, plus `env`.
            fn start_with(name: &str, sleep: Sleep, shell: &str, env: &[(&str, &str)], script: &str) -> Holder {
                let dir = std::env::temp_dir().join(format!("hamn-holder-{name}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let fake = dir.join("sleep");
                match sleep {
                    Sleep::Script(content) => {
                        std::fs::write(&fake, content).unwrap();
                        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
                    }
                    Sleep::Real => std::os::unix::fs::symlink("/bin/sleep", &fake).unwrap(),
                }
                let mut child = Command::new(shell)
                    .args(["-c", script])
                    .env_clear()
                    .env("PATH", &dir)
                    .env("HAMN_TEST_DIR", &dir)
                    .envs(env.iter().copied())
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn()
                    .unwrap();
                let shell = i32::try_from(child.id()).unwrap();
                let stdout = child.stdout.take().unwrap();
                let (sender, lines) = channel();
                std::thread::spawn(move || {
                    for line in BufReader::new(stdout).lines().map_while(std::result::Result::ok) {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                });
                Holder { dir, child, shell, lines, reaped: false }
            }

            /// Every line the holder printed until its output closed.
            fn output(&self) -> Vec<String> {
                let end = Instant::now() + DEADLINE;
                let mut lines = Vec::new();
                loop {
                    match self.lines.recv_timeout(end.saturating_duration_since(Instant::now())) {
                        Ok(line) => lines.push(line),
                        Err(RecvTimeoutError::Disconnected) => return lines,
                        Err(RecvTimeoutError::Timeout) => panic!("holder output still open after {DEADLINE:?}: {lines:?}"),
                    }
                }
            }

            /// Waits until the shell has exited, without reaping it: until
            /// `status`, its pid (the group's id) cannot be reused.
            fn exited(&self) {
                let end = Instant::now() + DEADLINE;
                while stat(self.shell).is_some_and(|(_, state, _)| state != 'Z') {
                    assert!(Instant::now() < end, "holder still running after {DEADLINE:?}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }

            /// Kills what is left of the group, then reaps the shell.
            fn status(&mut self) -> ExitStatus {
                self.exited();
                self.kill_group();
                self.reaped = true;
                self.child.wait().unwrap()
            }

            fn kill_group(&self) {
                // SAFETY: killpg(2) on the group of the shell this test
                // started and has not reaped, so the id is still its own.
                // An exiting leader may give EPERM; nothing is left to do.
                unsafe { libc::killpg(self.shell, libc::SIGKILL) };
            }

            /// The live processes in the holder's group, apart from the shell.
            fn members(&self) -> Vec<(i32, String)> {
                let mut members = Vec::new();
                for entry in std::fs::read_dir("/proc").unwrap().map_while(std::result::Result::ok) {
                    let Some(pid) = entry.file_name().to_str().and_then(|name| name.parse::<i32>().ok()) else {
                        continue;
                    };
                    if let Some((comm, state, group)) = stat(pid)
                        && pid != self.shell
                        && group == self.shell
                        && !matches!(state, 'Z' | 'X')
                    {
                        members.push((pid, comm));
                    }
                }
                members
            }

            /// The live `sleep` in the holder's group.
            fn sleep_pid(&self) -> i32 {
                let end = Instant::now() + DEADLINE;
                loop {
                    if let Some((pid, _)) = self.members().into_iter().find(|(_, comm)| comm == "sleep") {
                        return pid;
                    }
                    assert!(Instant::now() < end, "no sleep in the holder's group: {:?}", self.members());
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        impl Drop for Holder {
            /// Signals only the holder's own group, and only while its
            /// leader is unreaped, so the group id is still the holder's.
            fn drop(&mut self) {
                if !self.reaped {
                    self.kill_group();
                    let _ = self.child.wait();
                }
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        /// `(comm, state, process group)` of `pid` from `/proc/<pid>/stat`.
        fn stat(pid: i32) -> Option<(String, char, i32)> {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let (head, rest) = stat.rsplit_once(") ")?;
            let comm = head.split_once(" (")?.1.to_owned();
            let mut fields = rest.split(' ');
            let state = fields.next()?.chars().next()?;
            let group = fields.nth(1)?.parse().ok()?;
            Some((comm, state, group))
        }

        /// `comm` of a live process, or `None` once it is gone or a zombie.
        fn live_comm(pid: i32) -> Option<String> {
            stat(pid).filter(|(_, state, _)| !matches!(state, 'Z' | 'X')).map(|(comm, _, _)| comm)
        }

        /// A `sleep` that a PATH lookup finds but whose `exec` fails.
        const BROKEN_SLEEP: &str = "#!/nonexistent/interpreter\n";
        /// A wrapper `sleep` that becomes the real one.
        const WRAPPED_SLEEP: &str = "#!/bin/sh\nexec /bin/sleep \"$@\"\n";
        /// A wrapper `sleep` that waits on a FIFO nobody opens, so it stays
        /// the script; its final `exec` would fail.
        const GATED_SLEEP: &str = "#!/bin/sh\nread -r _ < \"$HAMN_TEST_DIR/gate\"\nexec /nonexistent/sleep \"$@\"\n";

        #[test]
        fn holder_prints_no_marker_when_sleep_cannot_exec() {
            let mut holder = Holder::start("broken", Sleep::Script(BROKEN_SLEEP));
            let lines = holder.output();
            assert!(!lines.iter().any(|line| line == HOLDER_READY), "{lines:?}");
            assert!(!holder.status().success());
        }

        fn assert_sleep_runs(holder: &mut Holder) {
            assert_eq!(holder.output(), [HOLDER_READY]);
            let pid = holder.sleep_pid();
            let end = Instant::now() + DEADLINE;
            while live_comm(pid).as_deref() != Some("sleep") {
                assert!(Instant::now() < end, "pid {pid} is {:?}, not sleep", live_comm(pid));
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(holder.child.try_wait().unwrap().is_none(), "holder ended while sleep runs");
        }

        #[test]
        fn holder_marker_means_sleep_is_running() {
            assert_sleep_runs(&mut Holder::start("running", Sleep::Script(WRAPPED_SLEEP)));
        }

        /// Finding 6 of the `ea2bbef` review: the fake `sleep` broke on a
        /// directory with a space, as under a `TMPDIR` with one.
        #[test]
        fn holder_tests_work_in_a_directory_with_a_space() {
            assert_sleep_runs(&mut Holder::start("with space", Sleep::Script(WRAPPED_SLEEP)));
        }

        /// Finding 2 of the `ea2bbef` review: a wrapper script named `sleep`
        /// has comm `sleep` from its start, before its own `exec`, which may
        /// still fail. The marker must wait for that `exec`.
        #[test]
        fn holder_marker_waits_for_a_wrapper_to_exec_its_sleep() {
            let mut holder = Holder::start("gated", Sleep::Script(GATED_SLEEP));
            let gate = std::ffi::CString::new(holder.dir.join("gate").to_str().unwrap()).unwrap();
            // SAFETY: mkfifo(3) on a path in this test's own directory.
            assert_eq!(unsafe { libc::mkfifo(gate.as_ptr(), 0o600) }, 0);
            let lines = holder.output();
            assert!(!lines.iter().any(|line| line == HOLDER_READY), "{lines:?}");
            assert!(!holder.status().success());
        }

        /// Finding 3 of the `ea2bbef` review: when the shell runs `sleep`
        /// itself (a builtin, as in ksh93, or here a function bash imports),
        /// its child never becomes `sleep` and the holder failed. Hamn's
        /// holder must run the `sleep` file on PATH.
        #[test]
        fn holder_runs_the_sleep_file_rather_than_the_shell_s_own() {
            let function = [("BASH_FUNC_sleep%%", "() { /bin/sleep \"$@\"; :; }")];
            let holder = Holder::start_with("function", Sleep::Real, "/bin/bash", &function, &holder_script());
            assert_eq!(holder.output(), [HOLDER_READY]);
            assert!(holder.members().iter().any(|(_, comm)| comm == "sleep"), "{:?}", holder.members());
        }

        #[test]
        fn holder_ends_its_sleep_when_terminated() {
            for (name, signal) in [("term", libc::SIGTERM), ("hup", libc::SIGHUP)] {
                let holder = Holder::start(name, Sleep::Script(WRAPPED_SLEEP));
                assert_eq!(holder.output(), [HOLDER_READY], "{name}");
                let pid = holder.sleep_pid();
                // SAFETY: kill(2) on the holder shell this test started.
                assert_eq!(unsafe { libc::kill(holder.shell, signal) }, 0, "{name}");
                holder.exited();
                let end = Instant::now() + DEADLINE;
                while live_comm(pid).is_some() {
                    assert!(Instant::now() < end, "{name}: sleep {pid} outlived its holder");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        /// Finding 4 of the `ea2bbef` review, between starting `sleep` and
        /// recording its pid: the holder must end and take `sleep` with it.
        #[test]
        fn holder_leaves_no_sleep_when_signalled_as_sleep_starts() {
            for (name, signal) in [("TERM", 15), ("HUP", 1)] {
                let script = holder_script_with(&format!("kill -s {name} $$"), true);
                let mut holder = Holder::start_with(&format!("starting-{name}"), Sleep::Real, "/bin/sh", &[], &script);
                holder.exited();
                let end = Instant::now() + DEADLINE;
                while !holder.members().is_empty() {
                    assert!(Instant::now() < end, "{name}: left behind {:?}", holder.members());
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert_eq!(holder.status().code(), Some(128 + signal), "{name}");
            }
        }

        /// Finding 5 of the `ea2bbef` review: cleanup killed whatever pid a
        /// file named, which after the process ended may be another one's.
        /// Here the file names this test's own victim, as a reused pid would.
        #[test]
        fn dropping_a_holder_spares_processes_outside_it() {
            let holder = Holder::start("spares", Sleep::Script(BROKEN_SLEEP));
            holder.output();
            let mut victim = Command::new("/bin/sh")
                .args(["-c", "trap 'exit 9' TERM; read -r line; exit 0"])
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            std::fs::write(holder.dir.join("sleep.pid"), victim.id().to_string()).unwrap();
            drop(holder);
            drop(victim.stdin.take());
            let victim = victim.wait().unwrap();
            assert_eq!(victim.code(), Some(0), "the holder's cleanup signalled {victim}");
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

    #[test]
    fn transitional_states_are_neither_running_nor_stopped() {
        let distros = parse_list_verbose("  NAME      STATE           VERSION\n  Ubuntu    Exporting       2\n").unwrap();
        assert!(!distros[0].running());
        assert!(!distros[0].stopped());
        assert_eq!(distros[0].row()["state"], "exporting");
    }
}
