//! A Docker command that builds an image, or checks a build: how long it may
//! run, and what of its output is shown. Every system uses it; which command
//! that is, and in which Docker Engine it works, is its caller's decision.
//!
//! - No byte of a secret that the caller names is in what comes out of here
//!   ([`patterns`], [`redacted`]), whatever a line was cut to.
//! - What is kept is bounded: lines of [`LINE`] bytes, a tail of
//!   [`TAIL_LINES`] and [`TAIL_BYTES`], an answer of [`ANSWER`].
#![cfg_attr(not(target_os = "macos"), allow(dead_code, reason = "service::image is its caller there"))]
use crate::{
    model::{Failure, Result},
    query_process::QueryProcess,
    stream::Events,
};
use serde_json::{Value, json};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::{collections::VecDeque, io::Write, process::ExitStatus, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    sync::Mutex,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// How long a build may take to stop after SIGTERM.
pub const GRACE: Duration = Duration::from_secs(10);
/// The end of the output that a failure carries.
const TAIL_LINES: usize = 50;
const TAIL_BYTES: usize = 16 * 1024;
/// The bytes of a line of output that are shown.
const LINE: usize = 4096;
/// The computer, as failures name it.
const HERE: &str = if cfg!(target_os = "macos") { "this Mac" } else { "this computer" };
/// How long the output of a command may stay open after its end.
const OPEN: Duration = Duration::from_secs(2);
/// How long a line beside a command waits for a reader of stderr that does not
/// read.
const READER: Duration = Duration::from_secs(2);
/// The answer of a command: that of a check holds the Dockerfile.
const ANSWER: usize = 4 * 1024 * 1024;
/// Entries, and characters of each, that a dry run shows of a build check.
const FINDINGS: usize = 50;
const FINDING: usize = 300;

/// The end of a command: its cancellation or its time limit.
pub struct Limit<'a> {
    pub cancel: &'a CancellationToken,
    pub end: Instant,
    pub seconds: u64,
    /// How long what runs at the end may take to stop.
    pub grace: Duration,
}

impl<'a> Limit<'a> {
    pub fn new(cancel: &'a CancellationToken, seconds: u64) -> Self {
        Self { cancel, end: Instant::now() + Duration::from_secs(seconds), seconds, grace: GRACE }
    }

    pub fn failure(&self) -> Failure {
        if self.cancel.is_cancelled() {
            Failure::new("cancelled", "cancelled before anything was changed; the service is as it was")
        } else {
            Failure::new("timeout", format!("the time limit of {} s ended before anything was changed; the service is as it was. --timeout gives more time", self.seconds))
        }
    }

    /// Why a dry run has no answer of Docker's check.
    pub fn not_checked(&self, failure: Failure) -> Value {
        not_checked(if failure.code == "timeout" {
            format!("the check did not end within {} s", self.seconds)
        } else {
            failure.message
        })
    }

    /// The seconds left, a part of one as a whole one, or the failure of the
    /// end.
    pub fn remaining(&self) -> Result<u64> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() || self.cancel.is_cancelled() {
            return Err(self.failure());
        }
        Ok(left.as_secs() + u64::from(left.subsec_nanos() > 0))
    }

    pub async fn over(&self) -> Failure {
        tokio::select! {
            _ = self.cancel.cancelled() => {}
            _ = tokio::time::sleep_until(self.end) => {}
        }
        self.failure()
    }
}

/// What to look for in output to hide `values`: each value, also without the
/// blanks around it, and each of its lines, since Docker puts its own text
/// before every line that a step prints. How short a line is does not matter:
/// a secret can be made of short ones. Only a line of brackets and commas
/// tells nothing, and is in most output.
pub fn patterns(values: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let mut patterns = Vec::new();
    for value in values {
        patterns.push(value.trim_ascii().to_vec());
        let lines: Vec<_> = value.split(|byte| matches!(byte, b'\n' | b'\r')).map(<[u8]>::trim_ascii).collect();
        if lines.len() > 1 {
            patterns.extend(lines.into_iter().filter(|line| !line.iter().all(|byte| b"{}[](),".contains(byte)))
                .map(<[u8]>::to_vec));
        }
        patterns.push(value);
    }
    patterns.retain(|pattern| !pattern.is_empty());
    patterns
}

/// The first `limit` bytes of `text`, where every part that belongs to one of
/// `secrets` is replaced, and no control character is left. A secret that
/// starts within the limit has to be in `text` as a whole.
pub fn redacted(text: &[u8], secrets: &[Vec<u8>], limit: usize) -> String {
    String::from_utf8_lossy(&hidden(text, secrets, limit)).chars().map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control()).collect()
}
/// The same with every other byte as it is.
pub fn hidden(text: &[u8], secrets: &[Vec<u8>], limit: usize) -> Vec<u8> {
    let mut hidden = vec![false; text.len()];
    mark(text, secrets, &mut hidden);
    shown(&text[..limit.min(text.len())], &hidden, false)
}
/// Sets those of `hidden` that belong to one of `secrets`, for each byte of `text`.
fn mark(text: &[u8], secrets: &[Vec<u8>], hidden: &mut [bool]) {
    for secret in secrets {
        for start in 0..(text.len() + 1).saturating_sub(secret.len()) {
            if text[start..].starts_with(secret) {
                hidden[start..start + secret.len()].fill(true);
            }
        }
    }
}
/// `within`: the byte before `text` was hidden, and is told already.
fn shown(text: &[u8], hidden: &[bool], mut within: bool) -> Vec<u8> {
    let mut shown = Vec::new();
    for (byte, hidden) in text.iter().zip(hidden) {
        if !hidden {
            shown.push(*byte);
        } else if !within {
            shown.extend_from_slice(b"[redacted]");
        }
        within = *hidden;
    }
    shown
}
/// `hidden` of a text that comes in pieces, whose bounds can be within a secret.
#[cfg_attr(target_os = "macos", allow(dead_code, reason = "macOS writes the log of a service in C"))]
pub struct Hiding {
    secrets: Vec<Vec<u8>>,
    /// The end of what came, from where a secret can begin that has not come to
    /// its end, and which of these bytes belong to another one.
    rest: Vec<u8>,
    hidden: Vec<bool>,
    within: bool,
}
#[cfg_attr(target_os = "macos", allow(dead_code, reason = "macOS writes the log of a service in C"))]
impl Hiding {
    pub fn new(secrets: Vec<Vec<u8>>) -> Self {
        Self { secrets, rest: Vec::new(), hidden: Vec::new(), within: false }
    }
    /// What can be shown now.
    pub fn next(&mut self, piece: &[u8]) -> Vec<u8> {
        self.rest.extend_from_slice(piece);
        self.hidden.resize(self.rest.len(), false);
        mark(&self.rest, &self.secrets, &mut self.hidden);
        let longest = self.secrets.iter().map(Vec::len).max().unwrap_or(0);
        let begins = |at: &usize| {
            let end = &self.rest[*at..];
            self.secrets.iter().any(|secret| secret.len() > end.len() && secret.starts_with(end))
        };
        let all = self.rest.len();
        self.take((all.saturating_sub(longest)..all).find(begins).unwrap_or(all))
    }
    /// No more comes.
    pub fn end(&mut self) -> Vec<u8> {
        self.take(self.rest.len())
    }
    fn take(&mut self, count: usize) -> Vec<u8> {
        let hidden: Vec<_> = self.hidden.drain(..count).collect();
        let text: Vec<_> = self.rest.drain(..count).collect();
        let shown = shown(&text, &hidden, self.within);
        self.within = hidden.last().copied().unwrap_or(self.within);
        shown
    }
}

/// The stderr of the Docker CLI.
pub struct Log {
    pub secrets: Vec<Vec<u8>>,
    /// The last lines, redacted and printable.
    pub tail: VecDeque<String>,
    /// The last line with which Docker says why it failed, without its prefix.
    pub error: Option<String>,
    /// Where the lines are shown while they come: on stderr (true) or as
    /// events of the TUI. None: nowhere.
    pub shown: Option<(bool, Option<Events>)>,
}

impl Log {
    pub fn new(secrets: Vec<Vec<u8>>) -> Self {
        Self { secrets, tail: VecDeque::new(), error: None, shown: None }
    }

    pub async fn read(&mut self, mut reader: impl AsyncRead + Unpin) -> std::io::Result<()> {
        // A secret that starts in the shown part of a line is held as a whole.
        let held = LINE + self.secrets.iter().map(Vec::len).max().unwrap_or(0);
        let mut line = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let count = reader.read(&mut buffer).await?;
            for byte in &buffer[..count] {
                if *byte == b'\n' {
                    self.add(&std::mem::take(&mut line)).await;
                } else if line.len() < held {
                    line.push(*byte);
                }
            }
            if count == 0 {
                if !line.is_empty() {
                    self.add(&line).await;
                }
                return Ok(());
            }
        }
    }

    async fn add(&mut self, line: &[u8]) {
        let line = redacted(line, &self.secrets, LINE);
        if let Some(error) = line.strip_prefix("ERROR: ") {
            let error = error.trim_start_matches("failed to build: ").trim_start_matches("failed to solve: ");
            self.error = Some(cut(error, 1024));
        }
        self.tell(&line).await;
        self.tail.push_back(line);
        while self.tail.len() > TAIL_LINES || self.tail.iter().map(String::len).sum::<usize>() > TAIL_BYTES {
            self.tail.pop_front();
        }
    }

    /// For a line that is not from a command, where no limit ends the wait for a
    /// reader.
    pub async fn show(&self, line: &str) {
        let told = self.tell(line);
        if matches!(self.shown, Some((true, _))) {
            let _ = tokio::time::timeout(READER, told).await;
        } else {
            told.await;
        }
    }

    async fn tell(&self, line: &str) {
        match &self.shown {
            Some((true, _)) => write(format!("{line}\n")).await,
            // A renderer that has gone does not stop the build.
            Some((false, Some(events))) => {
                let _ = events.send(json!({"type":"log", "text":format!("{line}\n")})).await;
            }
            _ => {}
        }
    }

    /// Why the command failed, in Docker's words when it had some. Its last
    /// line is none when a signal ended it: that is any line of its progress.
    pub fn reason(&self, status: ExitStatus) -> String {
        let last = || self.tail.iter().rev().find(|line| !line.trim().is_empty()).map(|line| cut(line, 1024));
        self.error.clone().or_else(|| if by_signal(status) { None } else { last() })
            .unwrap_or_else(|| format!("docker ended with {status}"))
    }
}

/// Held while a line goes to stderr, so that they stay in order.
static WRITING: Mutex<()> = Mutex::const_new(());
/// To stderr, which can take any time, since a terminal can be stopped. When this
/// is dropped, a thread stays with the line: it keeps a runtime from its end, but
/// not a process.
async fn write(line: String) {
    let turn = WRITING.lock().await;
    let written = tokio::task::spawn_blocking(move || {
        let _turn = turn;
        std::io::stderr().write_all(line.as_bytes())
    });
    let _ = written.await;
}

#[cfg(unix)]
fn by_signal(status: ExitStatus) -> bool {
    std::os::unix::process::ExitStatusExt::signal(&status).is_some()
}
/// Windows knows no such end.
#[cfg(not(unix))]
fn by_signal(_: ExitStatus) -> bool {
    false
}

pub fn cut(text: &str, characters: usize) -> String {
    text.chars().take(characters).collect()
}

/// Runs a Docker command to its end, or stops its process group at the end of
/// `limit`. Returns its status and stdout.
pub async fn run(command: Command, log: &mut Log, limit: &Limit<'_>) -> Result<(ExitStatus, Vec<u8>)> {
    let failed = |error: std::io::Error| Failure::new("operationFailed", format!("docker: {error}"));
    let (mut process, mut stdout, stderr) = QueryProcess::spawn(command).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Failure::new("cliUnavailable", format!("docker: not found on PATH. Building an image needs the Docker CLI with buildx on {HERE}"))
        } else {
            Failure::new("cliUnavailable", format!("docker: {error}"))
        }
    })?;
    #[cfg(unix)]
    let group = process.group();
    #[cfg(unix)]
    let running = AtomicBool::new(true);
    let work = async {
        let answer = async {
            let mut answer = Vec::new();
            let mut buffer = [0u8; 8192];
            loop {
                match stdout.read(&mut buffer).await? {
                    0 => return Ok(answer),
                    count => answer.extend_from_slice(&buffer[..count.min(ANSWER - answer.len())]),
                }
            }
        };
        let output = async { tokio::try_join!(answer, log.read(stderr)) };
        tokio::pin!(output);
        let mut read = None;
        let status = loop {
            tokio::select! {
                status = process.wait() => break status.map_err(failed)?,
                result = &mut output, if read.is_none() => read = Some(result),
            }
        };
        #[cfg(unix)]
        running.store(false, Ordering::Relaxed);
        // Its group is gone; a helper that left the group may hold the pipes.
        let read = loop {
            if let Some(read) = read {
                break read;
            }
            read = tokio::time::timeout(OPEN, &mut output).await.ok();
            // What is left of the output can also wait for a reader of stderr.
            if read.is_none() && (WRITING.try_lock().is_ok() || limit.remaining().is_err()) {
                break Err(std::io::Error::other("a helper keeps its output open"));
            }
        };
        read.map(|(answer, ())| (status, answer)).map_err(failed)
    };
    tokio::pin!(work);
    tokio::select! {
        result = &mut work => result,
        failure = limit.over() => {
            #[cfg(unix)]
            {
                if running.load(Ordering::Relaxed) {
                    // SAFETY: work has not reaped the leader, so its process group
                    // cannot be another one's.
                    unsafe { libc::kill(-group, libc::SIGTERM) };
                }
                let _ = tokio::time::timeout(limit.grace, &mut work).await;
            }
            // What outlives this is killed when process is dropped. Windows has
            // nothing to ask it with first.
            Err(failure)
        }
    }
}

pub fn not_checked(reason: String) -> Value {
    json!({"checked":false, "reason":reason, "error":null, "warnings":[], "omittedWarnings":0})
}

/// The answer of `docker buildx build --call=check,format=json`, without the
/// Dockerfile that it holds.
pub fn findings(answer: &Value, secrets: &[Vec<u8>]) -> Value {
    let text = |value: &Value| cut(&redacted(value.as_str().unwrap_or_default().as_bytes(), secrets, usize::MAX), FINDING);
    let line = |finding: &Value| finding["location"]["ranges"][0]["start"]["line"].as_u64();
    let warnings: Vec<_> = answer["warnings"].as_array().into_iter().flatten().collect();
    let shown: Vec<_> = warnings.iter().take(FINDINGS).map(|warning| {
        let message = [&warning["detail"], &warning["description"]].into_iter().map(text).find(|text| !text.is_empty());
        json!({"rule":text(&warning["ruleName"]), "message":message, "line":line(warning)})
    }).collect();
    let error = &answer["buildError"];
    json!({"checked":true, "reason":null,
        "error":error.is_object().then(|| json!({"message":text(&error["message"]), "line":line(error)})),
        "omittedWarnings":warnings.len() - shown.len(), "warnings":shown})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hide(text: &str, secrets: &[&str], limit: usize) -> String {
        redacted(text.as_bytes(), &secrets.iter().map(|secret| secret.as_bytes().to_vec()).collect::<Vec<_>>(), limit)
    }

    #[test]
    fn every_byte_of_a_secret_is_hidden_before_a_line_is_cut() {
        assert_eq!(hide("token=abcdef end", &["abcdef"], 99), "token=[redacted] end");
        // One secret inside another, two that overlap, and two side by side.
        assert_eq!(hide("x abcdef y", &["cd", "abcdef"], 99), "x [redacted] y");
        assert_eq!(hide("x abcdefgh y", &["abcdef", "cdefgh"], 99), "x [redacted] y");
        assert_eq!(hide("ababab", &["ab"], 99), "[redacted]");
        assert_eq!(hide("plain", &[], 99), "plain");
        assert_eq!(hide("a", &["longer than the text"], 99), "a");
        // The cut is where the text was cut, whatever became shorter before:
        // nothing of a secret that the limit splits is left.
        for limit in 0..=20 {
            let shown = hide("secret-1 and secret-2", &["secret-1", "secret-2"], limit);
            assert!(!shown.replace("[redacted]", "").contains("sec"), "{limit}: {shown}");
        }
        // Escape sequences and other control characters are gone.
        assert_eq!(hide("a\u{1b}[31mb\tc\r\u{7}", &[], 99), "a[31mb c");
        assert_eq!(redacted(b"\xff ok", &[], 99), "\u{fffd} ok");
    }

    /// However the text is cut, what is shown is that of the whole, and only what
    /// can be the beginning of a secret waits.
    #[test]
    fn a_secret_that_comes_in_pieces_is_hidden() {
        let secrets = ["hunter2", "abab", "ter2!", "x"].map(|secret| secret.as_bytes().to_vec());
        for text in ["key=hunter2;\n", "ababab hunter2! hunt", "xxhunhunter2", "aba", ""] {
            let whole = hidden(text.as_bytes(), &secrets, usize::MAX);
            for size in 1..=text.len().max(1) {
                let mut hiding = Hiding::new(secrets.to_vec());
                let mut shown: Vec<u8> = text.as_bytes().chunks(size).flat_map(|piece| hiding.next(piece)).collect();
                shown.extend(hiding.end());
                assert_eq!(String::from_utf8(shown), String::from_utf8(whole.clone()), "{text:?} by {size}");
            }
        }
        let mut hiding = Hiding::new(secrets.to_vec());
        assert_eq!((hiding.next(b"ready\n"), hiding.next(b"a hunt")), (b"ready\n".to_vec(), b"a ".to_vec()));
        assert_eq!(hiding.next(b"s\n"), b"hunts\n");
    }

    #[test]
    fn a_value_of_several_lines_is_hidden_line_by_line() {
        let found = |value: &str, output: &str| redacted(output.as_bytes(), &patterns(vec![value.as_bytes().to_vec()]), usize::MAX);
        for value in ["pin 12\nxyz789", " pin 12 \r\n\n\txyz789\n"] {
            assert_eq!(found(value, "#7 0.406 pin 12"), "#7 0.406 [redacted]", "{value:?}");
            assert_eq!(found(value, "#7 0.406 key: xyz789, end"), "#7 0.406 key: [redacted], end", "{value:?}");
        }
        assert_eq!(found("{\n  \"k\": 1\n},\n7", "{ } }, \"k\": 1 7"), "{ } }, [redacted] [redacted]");
        // A value of one line is hidden whatever it is; an empty one hides nothing.
        assert_eq!(found("{}", "a {} b"), "a [redacted] b");
        assert!(patterns(vec![Vec::new(), b" \n ".to_vec()]).iter().all(|pattern| pattern == b" \n "));
    }

    #[tokio::test]
    async fn the_time_left_is_never_nothing_before_the_end() {
        let (cancel, now) = (CancellationToken::new(), Instant::now());
        let left = |after: Duration| Limit { cancel: &cancel, end: now + after, seconds: 1, grace: GRACE }.remaining();
        assert_eq!(left(Duration::from_secs(3600)).unwrap(), 3600);
        assert_eq!(left(Duration::ZERO).unwrap_err().code, "timeout");
        cancel.cancel();
        assert_eq!(left(Duration::from_secs(3600)).unwrap_err().code, "cancelled");
    }

    #[tokio::test]
    async fn the_log_keeps_a_bounded_tail_and_the_reason() {
        let mut log = Log::new(vec![b"s3cret".to_vec()]);
        let mut text = String::new();
        for line in 0..100 {
            text.push_str(&format!("line {line}\n"));
        }
        text.push_str("ERROR: failed to build: failed to solve: no s3cret here\nwithout a line break");
        log.read(text.as_bytes()).await.unwrap();
        assert_eq!(log.tail.len(), TAIL_LINES);
        assert_eq!(log.tail.back().unwrap(), "without a line break");
        assert_eq!(log.error.as_deref(), Some("no [redacted] here"));
        // A secret at the cut of a long line, and one that begins after it.
        let mut log = Log::new(vec![b"s3cret".to_vec()]);
        let long = format!("{}s3cret{}s3cret\nnext\n", "x".repeat(LINE - 3), "y".repeat(100_000));
        log.read(long.as_bytes()).await.unwrap();
        assert_eq!(log.tail[0], format!("{}[redacted]", "x".repeat(LINE - 3)));
        assert_eq!(log.tail[1], "next");
        let mut log = Log::new(Vec::new());
        log.read(format!("{}\n", "z".repeat(3000)).repeat(20).as_bytes()).await.unwrap();
        assert!(log.tail.iter().map(String::len).sum::<usize>() <= TAIL_BYTES && log.tail.len() == 5);
    }

    #[test]
    fn a_check_tells_rules_and_lines_without_the_dockerfile() {
        // As docker buildx 0.39 answers.
        let at = |line: u32| json!({"ranges":[{"start":{"line":line}, "end":{"line":line}}]});
        let answer = json!({"sources":[{"filename":"Dockerfile", "data":"RlJPTQ=="}],
            "warnings":[{"ruleName":"MaintainerDeprecated", "description":"general", "detail":"has s3cret\u{1b}", "location":at(2)},
                {"ruleName":"Not-s3cret\u{1b}", "detail":"", "description":"general"}],
            "buildError":{"message":"unknown instruction: RNU", "location":at(3)}});
        assert_eq!(findings(&answer, &[b"s3cret".to_vec()]), json!({"checked":true, "reason":null, "omittedWarnings":0,
            "warnings":[{"rule":"MaintainerDeprecated", "message":"has [redacted]", "line":2},
                {"rule":"Not-[redacted]", "message":"general", "line":null}],
            "error":{"message":"unknown instruction: RNU", "line":3}}));
        let clean = findings(&json!({"warnings":null, "sources":[]}), &[]);
        assert!(clean["warnings"] == json!([]) && clean["error"].is_null(), "{clean}");
        let many = findings(&json!({"warnings":vec![json!({"ruleName":"R", "description":"d".repeat(5000)}); 70]}), &[]);
        assert!(many["warnings"].as_array().unwrap().len() == FINDINGS && many["omittedWarnings"] == 20, "{many}");
        assert_eq!(many["warnings"][0]["message"].as_str().unwrap().len(), FINDING);
    }

    #[cfg(unix)]
    const HOW: &str = "HAMN_BUILD_TEXT_TEST_HOW";
    /// About 74 KB: more than a pipe holds, and what is left then fits into that of
    /// the command, which ends.
    #[cfg(unix)]
    const LINES: usize = 7500;
    /// A build in a process of its own, whose stderr nobody reads until `until`
    /// says so of what it wrote to stdout. Returns stdout and stderr.
    #[cfg(unix)]
    async fn unread(how: &str, until: impl Fn(&str) -> bool) -> (String, String) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "build_text::tests::child", "--ignored", "--nocapture"]).env(HOW, how)
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped())
            .kill_on_drop(true).spawn().unwrap();
        let (mut stdout, mut stderr) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
        let (mut said, mut shown, mut buffer) = (String::new(), String::new(), [0u8; 4096]);
        let all = async {
            while !until(&said) {
                let count = stdout.read(&mut buffer).await.unwrap();
                assert!(count > 0, "it ended after {said:?}");
                said.push_str(str::from_utf8(&buffer[..count]).unwrap());
            }
            tokio::try_join!(stdout.read_to_string(&mut said), stderr.read_to_string(&mut shown)).unwrap();
        };
        let ended = tokio::time::timeout(Duration::from_secs(40), all).await;
        assert!(ended.is_ok(), "{how}: it stands still after {said:?}");
        (said, shown)
    }
    /// The numbers of the lines of the build that `child` runs.
    #[cfg(unix)]
    fn numbers(shown: &str) -> Vec<usize> {
        shown.lines().filter_map(|line| line.strip_prefix("line ")?.parse().ok()).collect()
    }

    /// A terminal that was stopped, or a pipe that nobody reads.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_reader_that_does_not_read_holds_no_build_beyond_its_end() {
        for (how, code) in [("limit", "timeout"), ("cancel", "cancelled")] {
            let (said, shown) = unread(how, |said| said.contains("ended ")).await;
            assert!(said.contains(&format!("ended {code}\n")), "{how}: {said}");
            let numbers = numbers(&shown);
            assert!(numbers.len() > 10 && numbers.iter().copied().eq(1..=numbers.len()), "{how}: {numbers:?}");
        }
    }

    /// It reads again later than the output of a Docker that has ended may stay
    /// open: nothing is lost, and the build did not fail.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_reader_that_comes_back_gets_every_line_in_order() {
        let (said, shown) = unread("wait", |said| said.contains("late\n")).await;
        assert!(said.contains("ended well\n"), "{said}");
        assert!(numbers(&shown).into_iter().eq(1..=LINES), "{} lines", numbers(&shown).len());
        assert!(shown.find("before").unwrap() < shown.find("line 1\n").unwrap() && shown.trim_end().ends_with("after"));
    }

    /// Only as the child of the two tests above.
    #[cfg(unix)]
    #[tokio::test]
    #[ignore = "a part of the tests with a reader that does not read"]
    async fn child() {
        let Ok(how) = std::env::var(HOW) else { return };
        let say = |text: &str| {
            println!("{text}");
            std::io::stdout().flush().unwrap();
        };
        let cancel = CancellationToken::new();
        let seconds = if how == "limit" { 2 } else { 60 };
        let limit = Limit { grace: Duration::from_secs(1), ..Limit::new(&cancel, seconds) };
        let mut log = Log { shown: Some((true, None)), ..Log::new(Vec::new()) };
        let lines = if how == "wait" { LINES } else { 1_000_000_000 };
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "n=0; while [ $n -lt $0 ]; do n=$((n + 1)); echo line $n; done >&2", &lines.to_string()]);
        log.show("before").await;
        // Not in the runtime, which must not stand still either.
        let (then, end) = (how.clone(), cancel.clone());
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(if then == "wait" { 5 } else { 2 }));
            match then.as_str() {
                "wait" => say("late"),
                "cancel" => end.cancel(),
                _ => {}
            }
        });
        let ended = run(command, &mut log, &limit).await;
        log.show("after").await;
        say(&format!("ended {}", ended.map_or_else(|failure| failure.code, |(status, _)| if status.success() { "well".into() } else { status.to_string() })));
        // Without a wait for the line that nobody took.
        std::process::exit(0);
    }
}
