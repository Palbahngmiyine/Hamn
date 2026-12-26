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
//!   (`docker_build`) keeps apart from one that the user built of the same files.
//!   Where it does not, and the user's has no name, the tag stays and is told.
//!   Tags and images of the user, and the build cache, stay.
//! - No name of the definition becomes a variable of the Docker CLI, which
//!   runs on this Mac: a definition can come from elsewhere.
//! - No value of `image.build.secrets` or `secretEnv` is on a command line.
//!   One of `image.build.args` is. Output of the build is redacted with the
//!   values of the secrets that are in this environment or stored for the
//!   service, before it is cut to size: the whole value and, since Docker prints
//!   line by line, each of its lines, but not one of brackets and commas alone. A build argument is no
//!   secret: Docker shows it in the names of the steps that use it, and so does
//!   this output. A dry run hides it, also in what Docker's check says.
//! - A failure of a service has `details` with its `stage`: "build" for what is
//!   refused or fails here, "definition" when the time ends before that.
use crate::{
    build_text::{GRACE, Limit, Log, patterns, run},
    core,
    docker_build::{self, Cli, Secret},
    model::{BuiltImage, Failure, Request, Result, is_service, no_docker},
    service::policy::{Definition, Field, Host},
    stream::Events,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    io::{Read, Write},
    os::unix::ffi::OsStrExt,
    path::Path,
    process::ExitStatus,
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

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
    let mut log = Log::new(patterns(secret_values(&plan)));
    let not_built = |failure, output: &VecDeque<String>| failed("build", untouched(failure, &plan), output);
    let build = match Build::prepare(&plan["definition"], &limit, &mut log).await {
        Ok(build) => build,
        Err(failure) => return Err(not_built(failure, &log.tail)),
    };
    let tag = temporary_tag().map_err(|e| not_built(Failure::new("operationFailed", e), &log.tail))?;
    let earlier = build.earlier(&limit).await.map_err(|failure| not_built(failure, &log.tail))?;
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
    let Err(reason) = build.untag(&tag, &earlier).await else { return result };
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
        let mut hidden = secret_values(&plan);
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
            Ok(build) => build.docker.check(&limit, &mut log).await,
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
        let more = if names(&plan["definition"]["connects"]).next().is_some() {
            ", and longer when a service of connects has to start first"
        } else {
            ""
        };
        warnings.push(format!("the service is {is}: vm apply --start stops the present version once the new one can be started, and open connections end. \
            If the new version does not answer, it can take up to {AWAY_SECONDS} s until the previous one answers again{more}. Without --start vm apply is refused until vm stop"));
    }
    if !created && let Some(folder) = plan["definition"]["data"]["mountPoint"].as_str() {
        warnings.push(format!("the data disk is not rolled back: what a new version writes in {folder} stays, also when vm apply --start goes back to the previous version"));
    }
    if !warnings.is_empty() {
        plan["warnings"] = warnings.into();
    }
    plan
}

/// Every value that output may not show: from this environment, and what Hamn
/// has stored for the service, which a file of the build can have too.
fn secret_values(plan: &Value) -> Vec<Vec<u8>> {
    let definition = &plan["definition"];
    let given = names(&definition["image"]["build"]["secrets"]).chain(names(&definition["secretEnv"]))
        .filter_map(std::env::var_os).map(|value| value.as_bytes().to_vec());
    let home = std::env::var_os("HOME").unwrap_or_default();
    given.chain(stored_secrets(Path::new(&home), plan["profile"].as_str().unwrap_or_default())).collect()
}

/// The values of `secretEnv` in config.yaml, and in the version to which an
/// interrupted replacement goes back. None of a file that is not there or that
/// is not valid, which the C core judges.
fn stored_secrets(home: &Path, service: &str) -> Vec<Vec<u8>> {
    let read = |name: &str| std::fs::read_to_string(home.join(".hamn").join(service).join(name)).ok();
    let before = read("service-replacement.json").and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|record| record["previousConfig"].as_str().map(String::from));
    let secret_env = Field::named("secretEnv").expect("a setting of every service");
    let mut values = Vec::new();
    for text in read("config.yaml").into_iter().chain(before) {
        let Ok(stored) = Definition::parse_stored(Host::Posix, service, text.as_bytes()) else { continue };
        let names = stored.entries(secret_env).map(|(_, name)| name.to_owned()).collect::<Vec<_>>();
        values.extend(names.iter().filter_map(|name| Some(stored.secret(name)?.expose().into())));
    }
    values
}

fn names(list: &Value) -> impl Iterator<Item = &str> {
    list.as_array().into_iter().flatten().filter_map(Value::as_str)
}

/// A build that can run: the definition is accepted, every secret has a value,
/// the Docker VM runs and the CLI has buildx.
struct Build {
    profile: String,
    docker: docker_build::Build,
    /// What no message of Docker may show.
    hidden: Vec<Vec<u8>>,
}

impl Build {
    async fn prepare(definition: &Value, limit: &Limit<'_>, log: &mut Log) -> Result<Self> {
        let settings = &definition["image"]["build"];
        let text = |value: &Value| value.as_str().map(String::from)
            .ok_or_else(|| Failure::new("coreProtocol", "the plan has no image.build"));
        let args: Vec<_> = settings["args"].as_object().into_iter().flatten()
            .map(|(name, value)| Ok((name.clone(), text(value)?))).collect::<Result<_>>()?;
        let secrets = docker_build::secrets(names(&settings["secrets"]))?;
        let profile = text(&definition["image"]["profile"])?;
        let endpoint = tokio::select! {
            endpoint = endpoint(&profile) => endpoint?,
            failure = limit.over() => return Err(failure),
        };
        // The C core resolved both paths and saw that they are inside the
        // folder of the definition. They could be swapped before Docker reads
        // them, but only by this user, who can build anything anyway: the
        // check is against mistakes and no security border.
        let docker = docker_build::Build {
            cli: Cli { program: "docker".into(), before: Vec::new(), endpoint, folder: EMPTY.into() },
            platform: Some("linux/arm64"),
            context: text(&settings["context"])?,
            dockerfile: text(&settings["dockerfile"])?,
            args,
            secrets: secrets.into_iter().map(|(name, value)| (name, Secret::Value(value))).collect(),
        };
        docker.cli.has_buildx(log, limit).await?;
        Ok(Self { profile, docker, hidden: log.secrets.clone() })
    }

    /// The IDs of the images that have the label of a build. Such a one is the
    /// user's, and a build can come to the same image (`docker_build`). Also those
    /// with a name, which another program can take away while this one builds.
    async fn earlier(&self, limit: &Limit<'_>) -> Result<Vec<String>> {
        let label = format!("label={}={}", docker_build::LABEL, docker_build::BUILT);
        let list = ["image", "ls", "--all", "--no-trunc", "--filter", &label, "--format", "{{.ID}}"];
        let mut said = Log::new(self.hidden.clone());
        let (status, answer) = run(self.docker.cli.command(&list), &mut said, limit).await?;
        if !status.success() {
            return Err(Failure::new("operationFailed", format!("the Docker VM {} does not list its images: {}", self.profile, said.reason(status))));
        }
        Ok(String::from_utf8_lossy(&answer).lines().map(str::to_owned).collect())
    }

    /// Builds the image, tags it, and returns its ID.
    async fn run(&self, tag: &str, limit: &Limit<'_>, log: &mut Log) -> Result<String> {
        log.show(&format!("Building the image in the Docker VM {}", self.profile)).await;
        self.docker.run(tag, limit, log).await?;
        self.id(tag, limit).await?
            .map_err(|reason| Failure::new("operationFailed", format!("the Docker VM {} does not know the image that it built: {reason}", self.profile)))
    }

    /// The ID by which the daemon knows the image, or why it tells none. What a
    /// store takes for the ID of an image differs (the digest of its configuration
    /// or of its manifest), so the daemon is asked.
    async fn id(&self, tag: &str, limit: &Limit<'_>) -> Result<std::result::Result<String, String>> {
        let (status, answer, said) = self.inspect("{{.Id}}", tag, limit).await?;
        let id = answer.trim().to_owned();
        let digits = id.strip_prefix("sha256:").unwrap_or_default();
        let is_id = digits.len() == 64 && digits.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'));
        Ok(if status.success() && is_id { Ok(id) } else { Err(said.reason(status)) })
    }

    async fn inspect(&self, format: &str, tag: &str, limit: &Limit<'_>) -> Result<(ExitStatus, String, Log)> {
        let mut said = Log::new(self.hidden.clone());
        let (status, answer) = run(self.docker.cli.command(&["image", "inspect", "--format", format, tag]), &mut said, limit).await?;
        Ok((status, String::from_utf8_lossy(&answer).into_owned(), said))
    }

    /// Removes the tag, and with it the image if nothing else names it. Then it has
    /// to be Hamn's: the tag stays on one that was there before and has no other
    /// name now. The temporary one of another build is none: both could see that of the
    /// other and take away their own. A build that did not get to its tag has none.
    async fn untag(&self, tag: &str, earlier: &[String]) -> std::result::Result<(), String> {
        let never = CancellationToken::new();
        let limit = Limit { cancel: &never, end: Instant::now() + UNTAG, seconds: UNTAG.as_secs(), grace: GRACE };
        let mut log = Log::new(self.hidden.clone());
        let removed = async {
            if !earlier.is_empty() {
                match self.id(tag, &limit).await? {
                    Ok(id) if earlier.contains(&id) => {
                        let (status, names, said) = self.inspect("{{range .RepoTags}}{{println .}}{{end}}", tag, &limit).await?;
                        if !status.success() {
                            return Ok(Err(said.reason(status)));
                        }
                        if names.lines().all(|name| name.is_empty() || name == tag || name.starts_with(docker_build::TEMPORARY)) {
                            return Ok(Err("the same image was there before, has no other name and would go with it".to_owned()));
                        }
                    }
                    Ok(_) => {}
                    Err(reason) => return Ok(Err(reason)),
                }
            }
            let (status, _) = run(self.docker.cli.command(&["image", "rm", tag]), &mut log, &limit).await?;
            Ok(if status.success() { Ok(()) } else { Err(log.reason(status)) })
        };
        match removed.await {
            Ok(Err(reason)) if !reason.contains("No such image") => Err(reason),
            Ok(_) => Ok(()),
            Err(Failure { code, .. }) if code == "timeout" => Err(format!("docker did not answer for {} s", limit.seconds)),
            Err(failure) => Err(failure.message),
        }
    }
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

fn temporary_tag() -> std::io::Result<String> {
    let mut random = [0u8; 16];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    Ok(docker_build::temporary_tag(random))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A build whose `docker` is this shell script, and its folder.
    fn with_docker(label: &str, script: &str) -> (Build, std::path::PathBuf) {
        let folder = std::env::temp_dir().join(format!("hamn-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let program = folder.join("docker");
        std::fs::write(&program, format!("#!/bin/sh\ncd \"$(dirname \"$0\")\"\necho \"$*\" >>asked\n{script}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cli = Cli {
            program: program.to_str().unwrap().into(), before: Vec::new(), endpoint: "unix:///none".into(), folder: "/".into(),
        };
        let docker = docker_build::Build {
            cli, platform: None, context: String::new(), dockerfile: String::new(), args: Vec::new(), secrets: Vec::new(),
        };
        (Build { profile: "default".into(), docker, hidden: patterns(vec![b"canary-1".to_vec()]) }, folder)
    }

    /// The user's image has its name when the build begins and loses it meanwhile.
    #[tokio::test]
    async fn the_last_name_of_an_image_that_was_there_before_stays() {
        let id = format!("sha256:{}", "a".repeat(64));
        for (label, names, is_removed) in [
            ("last", "hamn-tag", false),
            ("other", "hamn-tag\nmine:1", true),
            // That of another build, which takes it away at the same time.
            ("both", "hamn-tag\nhamn.invalid/build:0123", false),
        ] {
            let script = format!(
                "case \"$*\" in *' ls '*dangling*) ;; *' ls '*) echo {id};; *RepoTags*) printf '{names}\\n';; *inspect*) echo {id};; esac"
            );
            let (build, folder) = with_docker(label, &script);
            let never = CancellationToken::new();
            let limit = Limit::new(&never, 60);
            let earlier = build.earlier(&limit).await.unwrap();
            let untagged = build.untag("hamn-tag", &earlier).await;
            let asked = std::fs::read_to_string(folder.join("asked")).unwrap();
            std::fs::remove_dir_all(&folder).unwrap();
            assert_eq!((untagged.is_ok(), asked.contains("image rm hamn-tag")), (is_removed, is_removed), "{untagged:?}\n{asked}");
        }
    }

    #[tokio::test]
    async fn what_docker_says_beside_the_build_shows_no_secret() {
        let (build, folder) = with_docker("secret", "echo 'ERROR: no canary-1 here' >&2; exit 1");
        let never = CancellationToken::new();
            let limit = Limit::new(&never, 60);
        let told = [
            build.earlier(&limit).await.unwrap_err().message,
            build.id("hamn-tag", &limit).await.unwrap().unwrap_err(),
            build.untag("hamn-tag", &[]).await.unwrap_err(),
        ];
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(told.iter().all(|text| text.contains("no [redacted] here")), "{told:?}");
    }

    /// Also when the environment of this command has them no more.
    #[test]
    fn the_stored_secrets_are_hidden_in_a_build() {
        let home = std::env::temp_dir().join(format!("hamn-stored-secrets-{}", std::process::id()));
        let folder = home.join(".hamn/web");
        std::fs::create_dir_all(&folder).unwrap();
        let config = |value: &str| {
            let text = "apiVersion: hamn/v1\nkind: Service\nmetadata: {name: web}\nspec:\n  image: {profile: default, reference: nginx}\n  \
                port: 80\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n  secretEnv: [KEY]\n";
            let mut web = Definition::parse(Host::Posix, text.as_bytes()).unwrap();
            for (key, value) in [("stored.imageId", format!("sha256:{}", "0a".repeat(32))), ("stored.rootDisk", "root-1.img".into())] {
                web.set(Field::named(key).unwrap(), &value).unwrap();
            }
            web.set_secret("KEY", value).unwrap();
            String::from_utf8(web.text().unwrap().as_bytes().to_vec()).unwrap()
        };
        let none = stored_secrets(&home, "web");
        std::fs::write(folder.join("config.yaml"), config("canary-now")).unwrap();
        let one = stored_secrets(&home, "web");
        std::fs::write(folder.join("service-replacement.json"), json!({"previousConfig": config("canary-before")}).to_string()).unwrap();
        let both = stored_secrets(&home, "web");
        std::fs::write(folder.join("config.yaml"), "kind: [").unwrap();
        let damaged = stored_secrets(&home, "web");
        std::fs::remove_dir_all(&home).unwrap();
        assert!(none.is_empty(), "{}", none.len());
        assert_eq!(one, [b"canary-now"]);
        assert_eq!(both, [&b"canary-now"[..], b"canary-before"]);
        assert_eq!(damaged, [b"canary-before"]);
    }

    #[test]
    fn a_failure_keeps_its_code_and_names_its_stage() {
        let failure = failed("definition", Failure::new("timeout", "late"), &VecDeque::from(["last".to_owned()]));
        assert!(failure.code == "timeout" && failure.details.unwrap() == json!({"stage":"definition", "rolledBack":null, "previousRunning":null, "output":["last"]}));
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
        for (connects, is_told) in [(json!(["db"]), true), (json!([]), false)] {
            let plan = with(&json!({"action":"configure", "definition":{"connects":connects}}), "running");
            assert_eq!(warnings(&plan).pop().unwrap().contains("longer when a service of connects has to start first"), is_told, "{plan}");
        }
        for (changes, state) in [(json!({"action":"configure"}), "stopped"), (json!({"action":"none"}), "running")] {
            assert!(with(&changes, state).get("warnings").is_none(), "{changes} {state}");
        }
        let said = |message: &str, version: Value| untouched(Failure::new("operationFailed", message), &json!({"profile":"web", "version":version})).message;
        assert_eq!(said("no", json!("v")), "no; service web was not changed");
        assert_eq!(said("no", Value::Null), "no");
        assert_eq!(said("late; the service is as it was", json!("v")), "late; the service is as it was");
    }
}
