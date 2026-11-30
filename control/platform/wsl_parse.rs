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

/// The line `vm start`'s holder prints inside the distribution once its
/// `sleep` is running.
pub const HOLDER_READY: &str = "hamn-holding";

/// The `/bin/sh -c` script of `vm start`'s holder, with shell builtins only
/// apart from `sleep`. `/bin/sh` (which WSL's own init uses for `[boot]
/// command`) finds `sleep` on the distribution's PATH, so a distribution
/// without `/bin/sleep` (NixOS-WSL) works too.
///
/// The marker proves `sleep` runs: the shell starts `sleep` in the
/// background and prints the marker only after `/proc/<pid>/stat` shows
/// that child as a live `sleep`, so after its `exec` (before it, the child
/// is still the shell). A `sleep` that cannot `exec` ends or turns zombie,
/// and the shell exits 126 without the marker; a child that never changes
/// within the bounded number of reads exits 125. Then the shell sends its
/// own output to `/dev/null`, so nothing is written to the pipe after Hamn
/// stops reading it, and waits for `sleep`. A HUP, INT or TERM to the shell,
/// or its exit, kills `sleep` (`trap`), so `sleep` does not outlive the
/// holder; a SIGKILL to the shell cannot be trapped.
///
/// The script holds no `"` or `\`: `wsl.exe` splits its `--exec` command
/// line with `CommandLineToArgvW` (microsoft/WSL `WslClient.cpp`), where
/// those two are the only special characters inside a quoted argument.
pub fn holder_script() -> String {
    [
        "trap 'kill $pid 2>/dev/null' HUP INT TERM EXIT",
        "command -v sleep >/dev/null || exit 127",
        "sleep 2147483647 </dev/null >/dev/null 2>&1 &",
        "pid=$!",
        "tries=0",
        "while :; do",
        "  read -r _ comm state _ 2>/dev/null </proc/$pid/stat || exit 126",
        "  case $state in Z|X) exit 126 ;; esac",
        "  case $comm in '(sleep)') break ;; esac",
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

    /// The holder script itself, run by a real `/bin/sh` with a PATH that
    /// holds only a fake `sleep`, so any other external command fails.
    #[cfg(target_os = "linux")]
    mod holder {
        use super::super::{HOLDER_READY, holder_script};
        use std::io::{BufRead, BufReader};
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;
        use std::process::{Child, Command, ExitStatus, Stdio};
        use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
        use std::time::{Duration, Instant};

        const DEADLINE: Duration = Duration::from_secs(10);

        /// The holder shell and its own PATH directory. Dropping it, after a
        /// pass or a failure, kills the shell and the `sleep` it recorded and
        /// removes the directory.
        struct Holder {
            dir: PathBuf,
            child: Child,
            lines: Receiver<String>,
        }

        impl Holder {
            /// `sleep` is the fake's file content; `{dir}` in it is replaced
            /// with this holder's directory.
            fn start(test: &str, sleep: &str) -> Holder {
                let dir = std::env::temp_dir().join(format!("hamn-holder-{test}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&dir);
                std::fs::create_dir_all(&dir).unwrap();
                let fake = dir.join("sleep");
                std::fs::write(&fake, sleep.replace("{dir}", dir.to_str().unwrap())).unwrap();
                std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
                let mut child = Command::new("/bin/sh")
                    .args(["-c", &holder_script()])
                    .env_clear()
                    .env("PATH", &dir)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let stdout = child.stdout.take().unwrap();
                let (sender, lines) = channel();
                std::thread::spawn(move || {
                    for line in BufReader::new(stdout).lines().map_while(std::result::Result::ok) {
                        if sender.send(line).is_err() {
                            break;
                        }
                    }
                });
                Holder { dir, child, lines }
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

            fn exit(&mut self) -> ExitStatus {
                let end = Instant::now() + DEADLINE;
                loop {
                    if let Some(status) = self.child.try_wait().unwrap() {
                        return status;
                    }
                    assert!(Instant::now() < end, "holder still running after {DEADLINE:?}");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }

            /// The pid the fake `sleep` recorded before it became `/bin/sleep`.
            fn sleep_pid(&self) -> i32 {
                let end = Instant::now() + DEADLINE;
                loop {
                    if let Some(pid) = std::fs::read_to_string(self.dir.join("sleep.pid"))
                        .ok()
                        .and_then(|text| text.trim().parse().ok())
                    {
                        return pid;
                    }
                    assert!(Instant::now() < end, "fake sleep recorded no pid");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }

        impl Drop for Holder {
            fn drop(&mut self) {
                if let Some(pid) = std::fs::read_to_string(self.dir.join("sleep.pid"))
                    .ok()
                    .and_then(|text| text.trim().parse::<i32>().ok())
                {
                    // SAFETY: kill(2) on a pid this test's fake recorded.
                    unsafe { libc::kill(pid, libc::SIGKILL) };
                }
                let _ = self.child.kill();
                let _ = self.child.wait();
                let _ = std::fs::remove_dir_all(&self.dir);
            }
        }

        /// `(comm) state` of a live process, or `None` once it is gone
        /// or a zombie.
        fn live_comm(pid: i32) -> Option<String> {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let (comm, rest) = stat.split_once(") ")?;
            let comm = comm.split_once(" (")?.1;
            (!rest.starts_with(['Z', 'X'])).then(|| comm.to_owned())
        }

        /// A `sleep` that a PATH lookup finds but whose `exec` fails.
        const BROKEN_SLEEP: &str = "#!/nonexistent/interpreter\n";
        /// A `sleep` that records its pid and becomes the real one.
        const RECORDING_SLEEP: &str = "#!/bin/sh\necho $$ > {dir}/sleep.pid\nexec /bin/sleep \"$@\"\n";

        #[test]
        fn holder_prints_no_marker_when_sleep_cannot_exec() {
            let mut holder = Holder::start("broken", BROKEN_SLEEP);
            let lines = holder.output();
            assert!(!lines.iter().any(|line| line == HOLDER_READY), "{lines:?}");
            assert!(!holder.exit().success());
        }

        #[test]
        fn holder_marker_means_sleep_is_running() {
            let mut holder = Holder::start("running", RECORDING_SLEEP);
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
        fn holder_ends_its_sleep_when_terminated() {
            for (name, signal) in [("term", libc::SIGTERM), ("hup", libc::SIGHUP)] {
                let mut holder = Holder::start(name, RECORDING_SLEEP);
                assert_eq!(holder.output(), [HOLDER_READY], "{name}");
                let pid = holder.sleep_pid();
                let shell = i32::try_from(holder.child.id()).unwrap();
                // SAFETY: kill(2) on the holder shell this test started.
                assert_eq!(unsafe { libc::kill(shell, signal) }, 0, "{name}");
                holder.exit();
                let end = Instant::now() + DEADLINE;
                while live_comm(pid).is_some() {
                    assert!(Instant::now() < end, "{name}: sleep {pid} outlived its holder");
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    #[test]
    fn transitional_states_are_neither_running_nor_stopped() {
        let distros = parse_list_verbose("  NAME      STATE           VERSION\n  Ubuntu    Exporting       2\n").unwrap();
        assert!(!distros[0].running());
        assert!(!distros[0].stopped());
        assert_eq!(distros[0].row()["state"], "exporting");
    }
}
