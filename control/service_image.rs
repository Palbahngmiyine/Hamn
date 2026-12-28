//! `vm apply` of a service, around the C core: builds the image of a
//! definition with `image.build`, and says what a dry run found.
//!
//! The C core alone reads the definition file, checks it, resolves the paths
//! of the build (service/definition.h) and changes the service. This module
//! asks it for a dry run, has the Docker CLI build what that names, and gives
//! the image ID back with the two versions the dry run reported, so that a
//! file or a service that changed during the build is refused (core/control.h).
//!
//! Contract:
//! - The build runs in the Docker VM `image.profile` and nowhere else:
//!   DOCKER_HOST names its socket, the builder is the one of that daemon, and
//!   the variables with which the user picks another one are left out. The
//!   user's Docker configuration stays, for registry logins. Nothing starts a
//!   VM, installs anything or allows a build the host network or privileges.
//! - Nothing in the folder of a definition runs on this Mac or reads a file
//!   outside it, as far as the Docker CLI can be told: a definition can come
//!   from elsewhere. buildx would run git in a build context, and the
//!   configuration of a repository there names programs; it is told to leave
//!   git alone. The CLI works in an empty folder ([`EMPTY`]), so that neither
//!   a relative entry of PATH nor the `cwd://` of a build policy, which buildx
//!   loads from beside the Dockerfile, leads to a file of the user. The C core
//!   refuses a build that could read the home folder (service/definition.h).
//! - Until the image exists no Hamn lock is held and the service is not
//!   touched. A failure before that says so: `details.rolledBack` is null.
//! - The build has a process group of its own. At a cancellation or at the
//!   time limit it gets SIGTERM, so that BuildKit stops the work in the VM,
//!   and what is left after [`GRACE`] is killed. The check of a dry run
//!   changes nothing in the VM and gets [`CHECK_GRACE`].
//! - The image has a tag of Hamn's own while it is needed. The tag is removed
//!   at every end but a killed hamn, and the image with it, which a label
//!   ([`LABEL`]) keeps apart from one that the user built of the same files.
//!   Tags and images of the user, and the build cache, stay.
//! - No name of the definition becomes a variable of the Docker CLI, which
//!   runs on this Mac: a definition can come from elsewhere.
//! - No value of `image.build.secrets` or `secretEnv` is on a command line.
//!   One of `image.build.args` is. Output of the build is redacted with the
//!   values of the secrets that are in this environment, before it is cut to
//!   size: the whole value and, since Docker prints line by line, each of its
//!   lines, but not one of brackets and commas alone. A build argument is no
//!   secret: Docker shows it in the names of the steps that use it, and so does
//!   this output. A dry run hides it, also in what Docker's check says.
//! - A failure of a service has `details` with its `stage`: "build" for what is
//!   refused or fails here, "definition" when the time ends before that.
use crate::{
    core,
    model::{BuiltImage, Failure, Request, Result, is_service, no_docker},
    query_process::QueryProcess,
    stream::Events,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    ffi::OsString,
    io::{Read, Write},
    os::unix::{ffi::OsStrExt, process::ExitStatusExt},
    process::ExitStatus,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

/// How long a build may take to stop after SIGTERM.
const GRACE: Duration = Duration::from_secs(10);
/// How long the check of a dry run may take: it can ask a registry.
const CHECK: Duration = Duration::from_secs(60);
/// The same as [`GRACE`] for that check. Short, since it comes out of the time
/// of the dry run, whose plan has to be told before its time limit.
const CHECK_GRACE: Duration = Duration::from_secs(1);
/// What a dry run keeps of its time for the answer.
const ANSWERING: Duration = Duration::from_secs(1);
/// How long a dry run asks whether the service is stopped.
const STATE: Duration = Duration::from_secs(5);
/// How long a service can be without an answer when a new version is started,
/// does not answer, and the one before comes back: two stops and two starts,
/// REPLACE_STOP_SEC and REPLACE_START_SEC of service/replace.c.
const AWAY_SECONDS: u64 = 2 * (35 + 75);
/// Where the Docker CLI works: a folder of macOS that is empty, and to which
/// only root can write.
const EMPTY: &str = "/var/empty";
/// What a dry run says in place of "unchanged" when an image is built.
const UNCHANGED: &str = "the definition is unchanged; whether the service is replaced is known only after the build";
/// How long the removal of the temporary tag may take, also after the end of
/// the command's own time limit.
const UNTAG: Duration = Duration::from_secs(30);
/// Is on every image that is built here. Docker deletes an image with its last
/// tag, and knows images by their content: without a label one that the user
/// built of the same files, and gave no name, would be the same image and go
/// with the temporary tag. It is always the same, so that an unchanged build
/// has an unchanged ID.
const LABEL: &str = "dev.hamn.build=1";
/// The end of the output that a failure carries.
const TAIL_LINES: usize = 50;
const TAIL_BYTES: usize = 16 * 1024;
/// The bytes of a line of output that are shown.
const LINE: usize = 4096;
/// The answer of a command: that of a check holds the Dockerfile.
const ANSWER: usize = 4 * 1024 * 1024;
/// Entries, and characters of each, that a dry run shows of a build check.
const FINDINGS: usize = 50;
const FINDING: usize = 300;

/// `vm apply` that changes something. For a service `request.timeout` bounds
/// all of it but the C core's way back to the previous version. For the other
/// kind the change has all of it, whatever the question for the kind took.
pub async fn apply(
    request: &Request,
    cancel: &CancellationToken,
    events: Option<&Events>,
) -> Result<Value> {
    let limit = Limit::new(cancel, request.timeout);
    // It only asks what the definition is. Its announcement of a change that
    // it does not make would be wrong on stderr, but its refusal is the answer.
    let mut dry_run = request.clone();
    (dry_run.dry_run, dry_run.start, dry_run.headless) = (true, false, false);
    let plan = core::call_control(&dry_run, cancel, None).await.inspect_err(|failure| {
        if request.headless {
            let _ = writeln!(std::io::stderr(), "hamn: {}", failure.message);
        }
    })?;
    if !is_service(&plan) {
        return core::call_control(request, cancel, events).await;
    }
    let mut change = request.clone();
    if !plan["definition"]["image"]["build"].is_object() {
        change.timeout = limit.remaining().map_err(|failure| failed("definition", failure, &VecDeque::new()))?;
        return core::call_control(&change, cancel, events).await;
    }
    let mut log = Log::new(patterns(secret_values(&plan["definition"])));
    let not_built = |failure, output: &VecDeque<String>| failed("build", untouched(failure, &plan), output);
    let build = match Build::prepare(&plan["definition"], &limit, &mut log).await {
        Ok(build) => build,
        Err(failure) => return Err(not_built(failure, &log.tail)),
    };
    let tag = temporary_tag().map_err(|e| not_built(Failure::new("operationFailed", e), &log.tail))?;
    let mut progress = Log { shown: Some((request.headless, events.cloned())), ..log };
    let built = build.run(&tag, &limit, &mut progress).await;
    let result = match built.and_then(|image_id| Ok((image_id, limit.remaining()?))) {
        Ok((image_id, remaining)) => {
            change.timeout = remaining;
            change.built = Some(BuiltImage {
                image_id,
                expected_version: plan["version"].as_str().unwrap_or_default().into(),
                definition_version: plan["definitionVersion"].as_str().unwrap_or_default().into(),
            });
            core::call_control(&change, cancel, events).await
        }
        Err(failure) => Err(not_built(failure, &progress.tail)),
    };
    let Err(reason) = build.untag(&tag).await else { return result };
    let left = format!("the temporary tag {tag} stays in the Docker VM {}: {reason}", build.profile);
    // Also where a failure has no place for it.
    progress.show(&left).await;
    result.map(|mut value| {
        match value["warnings"].as_array_mut() {
            Some(warnings) => warnings.push(left.into()),
            None => value["warnings"] = json!([left]),
        }
        value
    })
}

/// `failure`, at which the service is as it was, with the details that
/// core/control.h describes. The members that it leaves out do not apply.
fn failed(stage: &str, failure: Failure, output: &VecDeque<String>) -> Failure {
    Failure {
        details: Some(json!({"stage":stage, "rolledBack":null, "previousRunning":null, "output":output})),
        ..failure
    }
}

/// A failure before the change, which says that a service that is there stays
/// as it is: whoever reads of a failed build wonders about the running one.
fn untouched(mut failure: Failure, plan: &Value) -> Failure {
    let there = plan["version"].as_str().is_some_and(|version| !version.is_empty());
    if there && !failure.message.contains("the service is as it was") {
        failure.message.push_str(&format!("; service {} was not changed", plan["profile"].as_str().unwrap_or_default()));
    }
    failure
}

/// The plan of the C core, and what it said meanwhile, of which it knows no
/// better than "unchanged" for an image that has yet to be built.
async fn core_plan(request: &Request) -> Result<Value> {
    let (events, mut lines) = tokio::sync::mpsc::channel(16);
    let (result, said) = tokio::join!(
        async move { core::call_with_events(request, &events).await },
        async {
            let mut said = String::new();
            while let Some(line) = lines.recv().await {
                said.push_str(line["text"].as_str().unwrap_or_default());
            }
            said
        }
    );
    if request.headless {
        let _ = write!(std::io::stderr(), "{}", match &result {
            Ok(plan) if only_the_build_tells(plan) => said.replace(": unchanged\n", &format!(": {UNCHANGED}\n")),
            _ => said,
        });
    }
    result
}

fn only_the_build_tells(plan: &Value) -> bool {
    is_service(plan) && plan["action"] == "none" && plan["definition"]["image"]["build"].is_object()
}

/// The state of a service that is there, as `vm status` tells it.
async fn state(name: &str, rest: Duration) -> Option<String> {
    let request = Request { words: vec!["vm".into(), "status".into()], profile: Some(name.into()), timeout: STATE.as_secs(), ..Default::default() };
    let status = tokio::time::timeout(STATE.min(rest), core::call(&request)).await.ok()?.ok()?;
    status["state"].as_str().map(str::to_owned)
}

/// A dry run of `vm apply`: the plan of the C core, with what Docker's build
/// check says of an `image.build`, and `warnings`. `action` is "unknown" when
/// the definition is unchanged and only the build can tell whether the image is.
pub async fn plan(request: &Request) -> Result<Value> {
    let end = Instant::now() + Duration::from_secs(request.timeout);
    // The request's own limit would lose the plan with the rest.
    let rest = || end.saturating_duration_since(Instant::now()).saturating_sub(ANSWERING);
    let mut plan = core_plan(request).await?;
    if !is_service(&plan) {
        return Ok(plan);
    }
    let there = plan["version"].is_string();
    let state = if there { state(plan["profile"].as_str().unwrap_or_default(), rest()).await } else { None };
    let definition = plan["definition"].clone();
    if definition["image"]["build"].is_object() {
        // Docker puts the value of an argument into what it says of a line.
        let mut hidden = secret_values(&definition);
        hidden.extend(definition["image"]["build"]["args"].as_object().into_iter().flat_map(|args| args.values())
            .filter_map(Value::as_str).map(|value| value.as_bytes().to_vec()));
        let mut log = Log::new(patterns(hidden));
        let time = CHECK.min(rest().saturating_sub(CHECK_GRACE));
        let never = CancellationToken::new();
        let limit = Limit { cancel: &never, end: Instant::now() + time, seconds: time.as_secs(), grace: CHECK_GRACE };
        plan["buildCheck"] = match Build::prepare(&definition, &limit, &mut log).await {
            // vm apply refuses the same at once, whatever the Docker VM does.
            Err(failure) if failure.code == "invalidRequest" => return Err(failed("build", failure, &log.tail)),
            Err(failure) => limit.not_checked(failure),
            Ok(build) => build.check(&limit, &mut log).await,
        };
    }
    Ok(service_plan(plan, state.as_deref()))
}

/// What a dry run shows of a service: the values of `image.build.args`, which
/// can hold a credential, become their names, and `warnings` says what the
/// change would lose, interrupt or be refused for. The build check in `plan`
/// has them hidden already. `state` is that of a service that is there.
fn service_plan(mut plan: Value, state: Option<&str>) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    if only_the_build_tells(&plan) {
        plan["action"] = "unknown".into();
        warnings.push(UNCHANGED.into());
    }
    let mut build = false;
    if let Some(settings) = plan.pointer_mut("/definition/image/build") {
        build = true;
        if let Some(args) = settings["args"].as_object() {
            settings["args"] = args.keys().cloned().collect();
        }
    }
    let reason = plan["image"]["reason"].as_str().unwrap_or("the image is not known yet");
    if plan["image"]["checked"] == true && plan["image"]["id"].is_null() {
        warnings.push(format!("vm apply would be refused: {reason}"));
    }
    if let Some(error) = plan["buildCheck"]["error"]["message"].as_str() {
        warnings.push(format!("the build would fail: {error}"));
    }
    let created = plan["action"] == "create";
    let resized = plan["changes"].as_array().into_iter().flatten().any(|change| change["key"] == "rootGiB");
    const LOST: &str = "every file written outside the data disk is lost";
    match plan["rootDisk"].as_str() {
        Some("replaced") if !created => warnings.push(format!("the root disk is replaced, since {}: {LOST}",
            if resized { "rootGiB changes" } else { "this is another image" })),
        Some("unknown") if !created && build => warnings.push(format!("the root disk is replaced if the build makes another image than the present one: {LOST} then")),
        Some("unknown") if !created => warnings.push(format!("the root disk is replaced if this is another image, which is not known ({reason}): {LOST} then")),
        _ => {}
    }
    // A stopped one is changed without anybody noticing; the others are
    // registered, so that vm apply alone is refused.
    if plan["action"] != "none" && let Some(state) = state.filter(|state| *state != "stopped") {
        let is = if state == "unknown" { "in an unknown state" } else { state };
        warnings.push(format!("the service is {is}: vm apply --start stops the present version once the new one can be started, and open connections end. \
            If the new version does not answer, it can take up to {AWAY_SECONDS} s until the previous one answers again. Without --start vm apply is refused until vm stop"));
    }
    if !created && let Some(folder) = plan["definition"]["data"]["mountPoint"].as_str() {
        warnings.push(format!("the data disk is not rolled back: what a new version writes in {folder} stays, also when vm apply --start goes back to the previous version"));
    }
    if !warnings.is_empty() {
        plan["warnings"] = warnings.into();
    }
    plan
}

/// The end of a command: its cancellation or its time limit.
struct Limit<'a> {
    cancel: &'a CancellationToken,
    end: Instant,
    seconds: u64,
    /// How long what runs at the end may take to stop.
    grace: Duration,
}

impl<'a> Limit<'a> {
    fn new(cancel: &'a CancellationToken, seconds: u64) -> Self {
        Self { cancel, end: Instant::now() + Duration::from_secs(seconds), seconds, grace: GRACE }
    }

    fn failure(&self) -> Failure {
        if self.cancel.is_cancelled() {
            Failure::new("cancelled", "cancelled before anything was changed; the service is as it was")
        } else {
            Failure::new("timeout", format!("the time limit of {} s ended before anything was changed; the service is as it was. --timeout gives more time", self.seconds))
        }
    }

    /// Why a dry run has no answer of Docker's check.
    fn not_checked(&self, failure: Failure) -> Value {
        not_checked(if failure.code == "timeout" {
            format!("the check did not end within {} s", self.seconds)
        } else {
            failure.message
        })
    }

    /// The seconds left, a part of one as a whole one, or the failure of the
    /// end.
    fn remaining(&self) -> Result<u64> {
        let left = self.end.saturating_duration_since(Instant::now());
        if left.is_zero() || self.cancel.is_cancelled() {
            return Err(self.failure());
        }
        Ok(left.as_secs() + u64::from(left.subsec_nanos() > 0))
    }

    async fn over(&self) -> Failure {
        tokio::select! {
            _ = self.cancel.cancelled() => {}
            _ = tokio::time::sleep_until(self.end) => {}
        }
        self.failure()
    }
}

/// Every value that output may not show, from this environment.
fn secret_values(definition: &Value) -> Vec<Vec<u8>> {
    names(&definition["image"]["build"]["secrets"]).chain(names(&definition["secretEnv"]))
        .filter_map(std::env::var_os).map(|value| value.as_bytes().to_vec()).collect()
}

/// What to look for in output to hide `values`: each value, also without the
/// blanks around it, and each of its lines, since Docker puts its own text
/// before every line that a step prints. How short a line is does not matter:
/// a secret can be made of short ones. Only a line of brackets and commas
/// tells nothing, and is in most output.
fn patterns(values: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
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

fn names(list: &Value) -> impl Iterator<Item = &str> {
    list.as_array().into_iter().flatten().filter_map(Value::as_str)
}

/// The first `limit` bytes of `text`, where every part that belongs to one of
/// `secrets` is replaced, and no control character is left. A secret that
/// starts within the limit has to be in `text` as a whole.
fn redacted(text: &[u8], secrets: &[Vec<u8>], limit: usize) -> String {
    let mut hidden = vec![false; text.len()];
    for secret in secrets {
        for start in 0..(text.len() + 1).saturating_sub(secret.len()) {
            if text[start..].starts_with(secret) {
                hidden[start..start + secret.len()].fill(true);
            }
        }
    }
    let mut shown = Vec::new();
    for (index, byte) in text.iter().enumerate().take(limit) {
        if !hidden[index] {
            shown.push(*byte);
        } else if index == 0 || !hidden[index - 1] {
            shown.extend_from_slice(b"[redacted]");
        }
    }
    String::from_utf8_lossy(&shown).chars().map(|c| if c == '\t' { ' ' } else { c })
        .filter(|c| !c.is_control()).collect()
}

/// The stderr of the Docker CLI.
struct Log {
    secrets: Vec<Vec<u8>>,
    /// The last lines, redacted and printable.
    tail: VecDeque<String>,
    /// The last line with which Docker says why it failed, without its prefix.
    error: Option<String>,
    /// Where the lines are shown while they come: on stderr (true) or as
    /// events of the TUI. None: nowhere.
    shown: Option<(bool, Option<Events>)>,
}

impl Log {
    fn new(secrets: Vec<Vec<u8>>) -> Self {
        Self { secrets, tail: VecDeque::new(), error: None, shown: None }
    }

    async fn read(&mut self, mut reader: impl AsyncRead + Unpin) -> std::io::Result<()> {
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
        self.show(&line).await;
        self.tail.push_back(line);
        while self.tail.len() > TAIL_LINES || self.tail.iter().map(String::len).sum::<usize>() > TAIL_BYTES {
            self.tail.pop_front();
        }
    }

    async fn show(&self, line: &str) {
        match &self.shown {
            Some((true, _)) => {
                let _ = writeln!(std::io::stderr(), "{line}");
            }
            // A renderer that has gone does not stop the build.
            Some((false, Some(events))) => {
                let _ = events.send(json!({"type":"log", "text":format!("{line}\n")})).await;
            }
            _ => {}
        }
    }

    /// Why the command failed, in Docker's words when it had some. Its last
    /// line is none when a signal ended it: that is any line of its progress.
    fn reason(&self, status: ExitStatus) -> String {
        let last = || self.tail.iter().rev().find(|line| !line.trim().is_empty()).map(|line| cut(line, 1024));
        self.error.clone().or_else(|| if status.signal().is_none() { last() } else { None })
            .unwrap_or_else(|| format!("docker ended with {status}"))
    }
}

fn cut(text: &str, characters: usize) -> String {
    text.chars().take(characters).collect()
}

/// Runs a Docker command to its end, or stops its process group at the end of
/// `limit`. Returns its status and stdout.
async fn run(command: Command, log: &mut Log, limit: &Limit<'_>) -> Result<(ExitStatus, Vec<u8>)> {
    let failed = |error: std::io::Error| Failure::new("operationFailed", format!("docker: {error}"));
    let (mut process, mut stdout, stderr) = QueryProcess::spawn(command).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            Failure::new("cliUnavailable", "docker: not found on PATH. Building an image needs the Docker CLI with buildx on this Mac")
        } else {
            Failure::new("cliUnavailable", format!("docker: {error}"))
        }
    })?;
    let group = process.group();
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
        running.store(false, Ordering::Relaxed);
        // Its group is gone; a helper that left the group may hold the pipes.
        let read = match read {
            Some(read) => read,
            None => tokio::time::timeout(Duration::from_secs(2), &mut output).await
                .unwrap_or_else(|_| Err(std::io::Error::other("a helper keeps its output open"))),
        };
        read.map(|(answer, ())| (status, answer)).map_err(failed)
    };
    tokio::pin!(work);
    tokio::select! {
        result = &mut work => result,
        failure = limit.over() => {
            if running.load(Ordering::Relaxed) {
                // SAFETY: work has not reaped the leader, so its process group
                // cannot be another one's.
                unsafe { libc::kill(-group, libc::SIGTERM) };
            }
            // What outlives this is killed when process is dropped.
            let _ = tokio::time::timeout(limit.grace, &mut work).await;
            Err(failure)
        }
    }
}

/// Variables that decide where the Docker CLI works, or how. They are left
/// out of its environment.
const DOCKER_SETTINGS: [&str; 11] = [
    "DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_TLS", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH", "DOCKER_API_VERSION",
    "DOCKER_DEFAULT_PLATFORM", "DOCKER_CUSTOM_HEADERS", "DOCKER_BUILDKIT", "BUILDX_BUILDER", "BUILDKIT_PROGRESS",
];
/// Folders of the user's Docker configuration. Docker takes a relative one from
/// where it works, which is not where the user is.
const DOCKER_FOLDERS: [&str; 2] = ["DOCKER_CONFIG", "BUILDX_CONFIG"];

/// A build that can run: the definition is accepted, every secret has a value,
/// the Docker VM runs and the CLI has buildx.
struct Build {
    profile: String,
    endpoint: String,
    context: String,
    dockerfile: String,
    args: Vec<(String, String)>,
    secrets: Vec<(String, OsString)>,
}

impl Build {
    async fn prepare(definition: &Value, limit: &Limit<'_>, log: &mut Log) -> Result<Self> {
        let settings = &definition["image"]["build"];
        let text = |value: &Value| value.as_str().map(String::from)
            .ok_or_else(|| Failure::new("coreProtocol", "the plan has no image.build"));
        let args: Vec<_> = settings["args"].as_object().into_iter().flatten()
            .map(|(name, value)| Ok((name.clone(), text(value)?))).collect::<Result<_>>()?;
        let mut secrets = Vec::new();
        let mut missing = Vec::new();
        for name in names(&settings["secrets"]) {
            match std::env::var_os(name) {
                Some(value) => secrets.push((name.to_owned(), value)),
                None => missing.push(name),
            }
        }
        if !missing.is_empty() {
            return Err(Failure::new("invalidRequest", format!("spec.image.build.secrets: the environment of vm apply has no {}", missing.join(", "))));
        }
        let profile = text(&definition["image"]["profile"])?;
        let endpoint = tokio::select! {
            endpoint = endpoint(&profile) => endpoint?,
            failure = limit.over() => return Err(failure),
        };
        // The C core resolved both paths and saw that they are inside the
        // folder of the definition. They could be swapped before Docker reads
        // them, but only by this user, who can build anything anyway: the
        // check is against mistakes and no security border.
        let build = Self { profile, endpoint, context: text(&settings["context"])?,
            dockerfile: text(&settings["dockerfile"])?, args, secrets };
        let (status, _) = run(build.docker(&["buildx", "version"]), log, limit).await?;
        if !status.success() {
            return Err(Failure::new("cliUnavailable", format!("docker buildx: building an image needs the buildx plugin of the Docker CLI: {}", log.reason(status))));
        }
        Ok(build)
    }

    /// The Docker CLI, bound to the Docker VM.
    fn docker(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new("docker");
        for name in DOCKER_SETTINGS {
            command.env_remove(name);
        }
        for name in DOCKER_FOLDERS {
            // An empty one counts as none.
            if let Some(folder) = std::env::var_os(name).filter(|folder| !folder.is_empty())
                && let Ok(folder) = std::path::absolute(folder)
            {
                command.env(name, folder);
            }
        }
        // buildx looks for git unless both say no.
        command.env("BUILDX_GIT_INFO", "0").env("BUILDX_GIT_LABELS", "0");
        command.current_dir(EMPTY).env("DOCKER_HOST", &self.endpoint).args(arguments);
        command
    }

    /// `docker buildx build`, but for the context. "default" is the builder of
    /// the daemon itself; no other can have that name.
    fn buildx(&self) -> Command {
        let mut command = self.docker(&["buildx", "build", "--builder", "default", "--platform", "linux/arm64",
            "--progress", "plain", "--file", &self.dockerfile]);
        // On the command line and not in the environment, where a name of the
        // definition such as DYLD_INSERT_LIBRARIES would act on this Mac.
        for (name, value) in &self.args {
            command.args(["--build-arg", &format!("{name}={value}")]);
        }
        command
    }

    /// Builds the image, tags it, and returns the ID by which the daemon knows
    /// it. What a store takes for the ID of an image differs (the digest of
    /// its configuration or of its manifest), so the daemon is asked. Without
    /// attestations, which hold times, an unchanged build has an unchanged ID.
    async fn run(&self, tag: &str, limit: &Limit<'_>, log: &mut Log) -> Result<String> {
        log.show(&format!("Building the image in the Docker VM {}", self.profile)).await;
        let mut command = self.buildx();
        command.args(["--load", "--provenance=false", "--sbom=false", "--label", LABEL, "--tag", tag]);
        // Other users of this Mac can see a command line, but not the
        // environment. The variable has a name of Hamn's own, as above.
        for (index, (name, value)) in self.secrets.iter().enumerate() {
            let variable = format!("HAMN_BUILD_SECRET_{index}");
            command.args(["--secret", &format!("id={name},env={variable}")]).env(variable, value);
        }
        command.args(["--", &self.context]);
        let (status, _) = run(command, log, limit).await?;
        if !status.success() {
            return Err(Failure::new("operationFailed", format!("the image was not built: {}", log.reason(status))));
        }
        let mut said = Log::new(Vec::new());
        let (status, answer) = run(self.docker(&["image", "inspect", "--format", "{{.Id}}", tag]), &mut said, limit).await?;
        let id = String::from_utf8_lossy(&answer).trim().to_owned();
        let digits = id.strip_prefix("sha256:").unwrap_or_default();
        if !status.success() || digits.len() != 64 || !digits.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(Failure::new("operationFailed", format!("the Docker VM {} does not know the image that it built: {}", self.profile, said.reason(status))));
        }
        Ok(id)
    }

    /// Removes the tag, and with it the image if nothing else names it: it is
    /// never the user's, see [`LABEL`]. A build that did not get to its tag has
    /// none.
    async fn untag(&self, tag: &str) -> std::result::Result<(), String> {
        let never = CancellationToken::new();
        let limit = Limit { cancel: &never, end: Instant::now() + UNTAG, seconds: UNTAG.as_secs(), grace: GRACE };
        let mut log = Log::new(Vec::new());
        match run(self.docker(&["image", "rm", tag]), &mut log, &limit).await {
            Ok((status, _)) if status.success() => Ok(()),
            Ok((status, _)) => match log.reason(status) {
                reason if reason.contains("No such image") => Ok(()),
                reason => Err(reason),
            },
            Err(failure) if failure.code == "timeout" => Err(format!("docker did not answer for {} s", limit.seconds)),
            Err(failure) => Err(failure.message),
        }
    }

    /// Docker's own check of the Dockerfile, which builds nothing.
    async fn check(&self, limit: &Limit<'_>, log: &mut Log) -> Value {
        let mut command = self.buildx();
        command.args(["--call", "check,format=json", "--", &self.context]);
        match run(command, log, limit).await {
            // It ends with 1 for warnings as well as for an error.
            Ok((status, answer)) => match serde_json::from_slice::<Value>(&answer) {
                Ok(answer) if answer.is_object() => findings(&answer, &log.secrets),
                _ => not_checked(log.reason(status)),
            },
            Err(failure) => limit.not_checked(failure),
        }
    }
}

fn not_checked(reason: String) -> Value {
    json!({"checked":false, "reason":reason, "error":null, "warnings":[], "omittedWarnings":0})
}

/// The answer of `docker buildx build --call=check,format=json`, without the
/// Dockerfile that it holds.
fn findings(answer: &Value, secrets: &[Vec<u8>]) -> Value {
    let clean = |value: &Value, secrets: &[Vec<u8>]| cut(&redacted(value.as_str().unwrap_or_default().as_bytes(), secrets, usize::MAX), FINDING);
    let text = |value: &Value| clean(value, secrets);
    let line = |finding: &Value| finding["location"]["ranges"][0]["start"]["line"].as_u64();
    let warnings: Vec<_> = answer["warnings"].as_array().into_iter().flatten().collect();
    let shown: Vec<_> = warnings.iter().take(FINDINGS).map(|warning| {
        let message = [&warning["detail"], &warning["description"]].into_iter().map(text).find(|text| !text.is_empty());
        // The name of a rule is Docker's own.
        json!({"rule":clean(&warning["ruleName"], &[]), "message":message, "line":line(warning)})
    }).collect();
    let error = &answer["buildError"];
    json!({"checked":true, "reason":null,
        "error":error.is_object().then(|| json!({"message":text(&error["message"]), "line":line(error)})),
        "omittedWarnings":warnings.len() - shown.len(), "warnings":shown})
}

/// The Docker socket of a VM that runs.
async fn endpoint(profile: &str) -> Result<String> {
    let request = Request { words: vec!["vm".into(), "status".into()], profile: Some(profile.into()), timeout: 30, ..Default::default() };
    let status = core::call(&request).await
        .map_err(|failure| Failure::new("dockerUnavailable", format!("image.profile: {}", failure.message)))?;
    if is_service(&status) {
        return Err(no_docker(profile));
    }
    let state = status["state"].as_str().unwrap_or("unknown");
    if state != "running" {
        return Err(Failure::new("dockerUnavailable", format!(
            "the Docker VM {profile}, which builds the image, is {state}; start it with: hamn --headless vm start --profile {profile} --yes")));
    }
    let socket = status["dockerSocket"].as_str().ok_or_else(|| Failure::new("coreProtocol", "Docker socket missing"))?;
    Ok(format!("unix://{socket}"))
}

/// A tag that nobody else uses. The domain cannot exist, so no image is
/// pushed to it or pulled from it by mistake.
fn temporary_tag() -> std::io::Result<String> {
    let mut random = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("hamn.invalid/build:{token}"))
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
        let failure = failed("definition", Failure::new("timeout", "late"), &VecDeque::from(["last".to_owned()]));
        assert!(failure.code == "timeout" && failure.details.unwrap() == json!({"stage":"definition", "rolledBack":null, "previousRunning":null, "output":["last"]}));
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

    fn planned(changes: Value) -> Value {
        let mut plan = json!({"kind":"Service", "action":"configure", "changes":[], "rootDisk":"kept",
            "image":{"id":"sha256:1", "checked":true, "reason":null},
            "definition":{"image":{"profile":"default", "reference":"nginx"}, "env":["MODE"]}});
        for (key, value) in changes.as_object().unwrap() {
            plan[key] = value.clone();
        }
        service_plan(plan, None)
    }

    fn warnings(plan: &Value) -> Vec<&str> {
        names(&plan["warnings"]).collect()
    }

    #[test]
    fn a_plan_names_build_arguments_and_says_what_is_lost() {
        let image = json!({"profile":"default", "build":{"context":"/app", "args":{"NPM_TOKEN":"canary", "MODE":"canary"}}});
        let unknown = json!({"id":null, "checked":false, "reason":"it is built first"});
        let built = planned(json!({"rootDisk":"unknown", "image":unknown, "definition":{"image":image, "env":["MODE"]}}));
        assert!(!built.to_string().contains("canary"), "{built}");
        let mut args: Vec<_> = names(&built["definition"]["image"]["build"]["args"]).collect();
        args.sort_unstable();
        assert_eq!(args, ["MODE", "NPM_TOKEN"]);
        assert!(built["definition"]["image"]["build"]["context"] == "/app" && built["definition"]["env"] == json!(["MODE"]));
        assert!(warnings(&built).len() == 1 && warnings(&built)[0].contains("if the build makes another image"), "{built}");
        for (changes, expected) in [
            (json!({}), &[][..]),
            (json!({"rootDisk":"replaced", "changes":[{"key":"rootGiB"}]}), &["since rootGiB changes: every file written outside the data disk is lost"]),
            (json!({"rootDisk":"replaced", "changes":[{"key":"image.id"}]}), &["since this is another image: every file"]),
            (json!({"rootDisk":"unknown", "image":unknown}), &["not known (it is built first)"]),
            // A new service has nothing to lose.
            (json!({"rootDisk":"created", "action":"create"}), &[]),
            (json!({"rootDisk":"replaced", "action":"create"}), &[]),
            (json!({"rootDisk":"unknown", "action":"create", "image":unknown}), &[]),
            (json!({"rootDisk":"unknown", "action":"create", "image":{"id":null, "checked":true, "reason":"no such image"}}), &["would be refused: no such image"]),
            (json!({"definition":{"data":{"mountPoint":"/data"}}}), &["in /data stays"]),
            (json!({"action":"create", "definition":{"data":{"mountPoint":"/data"}}}), &[]),
            (json!({"buildCheck":{"checked":true, "error":{"message":"unknown instruction: RNU", "line":2}}}), &["the build would fail: unknown instruction: RNU"]),
        ] {
            let plan = planned(changes.clone());
            let said = warnings(&plan);
            assert_eq!(said.len(), expected.len(), "{changes}: {plan}");
            for (text, part) in said.iter().zip(expected) {
                assert!(text.contains(part), "{changes}: {text}");
            }
        }
    }

    #[test]
    fn a_plan_says_what_only_the_build_tells_and_what_a_start_interrupts() {
        let build = json!({"action":"none", "definition":{"image":{"profile":"default", "build":{"context":"/app", "args":{}}}}});
        let plan = planned(build.clone());
        assert!(plan["action"] == "unknown" && warnings(&plan) == [UNCHANGED], "{plan}");
        let same = planned(json!({"action":"none"}));
        assert!(same["action"] == "none" && same.get("warnings").is_none(), "{same}");
        let with = |changes: &Value, state| {
            let mut plan = json!({"kind":"Service", "changes":[], "rootDisk":"kept", "image":{"id":"sha256:1", "checked":true}});
            plan.as_object_mut().unwrap().extend(changes.as_object().unwrap().clone());
            service_plan(plan, Some(state))
        };
        for (state, is) in [("running", "running"), ("asleep", "asleep"), ("starting", "starting"), ("unknown", "in an unknown state")] {
            for changes in [&build, &json!({"action":"configure"})] {
                let plan = with(changes, state);
                let said = warnings(&plan).pop().unwrap();
                assert!(said.starts_with(&format!("the service is {is}: vm apply --start stops")) && said.contains("up to 220 s"), "{plan}");
            }
        }
        for (changes, state) in [(json!({"action":"configure"}), "stopped"), (json!({"action":"none"}), "running")] {
            assert!(with(&changes, state).get("warnings").is_none(), "{changes} {state}");
        }
        let said = |message: &str, version: Value| untouched(Failure::new("operationFailed", message), &json!({"profile":"web", "version":version})).message;
        assert_eq!(said("no", json!("v")), "no; service web was not changed");
        assert_eq!(said("no", Value::Null), "no");
        assert_eq!(said("late; the service is as it was", json!("v")), "late; the service is as it was");
    }

    #[test]
    fn a_check_tells_rules_and_lines_without_the_dockerfile() {
        // As docker buildx 0.39 answers.
        let at = |line: u32| json!({"ranges":[{"start":{"line":line}, "end":{"line":line}}]});
        let answer = json!({"sources":[{"filename":"Dockerfile", "data":"RlJPTQ=="}],
            "warnings":[{"ruleName":"MaintainerDeprecated", "description":"general", "detail":"has s3cret\u{1b}", "location":at(2)}],
            "buildError":{"message":"unknown instruction: RNU", "location":at(3)}});
        assert_eq!(findings(&answer, &[b"s3cret".to_vec()]), json!({"checked":true, "reason":null, "omittedWarnings":0,
            "warnings":[{"rule":"MaintainerDeprecated", "message":"has [redacted]", "line":2}],
            "error":{"message":"unknown instruction: RNU", "line":3}}));
        let clean = findings(&json!({"warnings":null, "sources":[]}), &[]);
        assert!(clean["warnings"] == json!([]) && clean["error"].is_null(), "{clean}");
        let many = findings(&json!({"warnings":vec![json!({"ruleName":"R", "description":"d".repeat(5000)}); 70]}), &[]);
        assert!(many["warnings"].as_array().unwrap().len() == FINDINGS && many["omittedWarnings"] == 20, "{many}");
        assert_eq!(many["warnings"][0]["message"].as_str().unwrap().len(), FINDING);
    }
}
