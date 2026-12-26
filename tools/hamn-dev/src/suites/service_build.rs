//! `vm apply` of a service with `image.build`, through the headless contract
//! of the real binary: what the Docker CLI is asked and told, what it may not
//! see, and what is left after each way in which it ends.
//!
//! The Docker CLI is a script that writes down its arguments and environment
//! and does what the case says; the Docker VM is this process, and its SSH
//! client a script that knows one image. The service is stored for real. That
//! a real buildx behaves like the script is for the live check.
use crate::runner::{self, case};
use crate::support::api_fixtures::{self, Completed};
use crate::support::pty::{self, Pty};
use crate::support::screen::RatatuiScreen;
use crate::support::services::{self, Owner, private_directory, private_file};
use crate::support::{hamn, tmp::TempDir};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

pub fn main(filters: &[String]) -> ExitCode {
    runner::run(
        "service-build",
        "an image is built in the Docker VM alone, without a trace of a secret, and leaves nothing behind",
        vec![
            case("a_built_image_becomes_the_service", a_built_image_becomes_the_service),
            case("the_build_knows_one_docker_and_no_other", the_build_knows_one_docker_and_no_other),
            case("no_name_of_a_definition_reaches_the_docker_command", no_name_of_a_definition_reaches_the_docker_command),
            case("what_is_missing_is_said_before_anything_runs", what_is_missing_is_said_before_anything_runs),
            case("a_failed_build_shows_its_end_without_secrets", a_failed_build_shows_its_end_without_secrets),
            case("an_image_of_the_user_without_a_name_is_not_removed", an_image_of_the_user_without_a_name_is_not_removed),
            case("a_failed_build_says_that_the_service_stays", a_failed_build_says_that_the_service_stays),
            case("a_secret_of_several_lines_is_hidden_line_by_line", a_secret_of_several_lines_is_hidden_line_by_line),
            case("a_change_during_the_build_is_refused", a_change_during_the_build_is_refused),
            case("a_cancelled_build_ends_completely", a_cancelled_build_ends_completely),
            case("a_closed_terminal_leaves_no_build_and_no_tag", a_closed_terminal_leaves_no_build_and_no_tag),
            case("a_build_goes_on_under_nohup", a_build_goes_on_under_nohup),
            case("a_closed_terminal_of_the_tui_leaves_no_build_and_no_tag", a_closed_terminal_of_the_tui_leaves_no_build_and_no_tag),
            case("a_build_that_ignores_the_time_limit_is_killed", a_build_that_ignores_the_time_limit_is_killed),
            case("a_dry_run_tells_what_the_check_found", a_dry_run_tells_what_the_check_found),
            case("a_check_that_does_not_stop_keeps_the_plan", a_check_that_does_not_stop_keeps_the_plan),
            case("a_folder_of_a_definition_gives_docker_no_program_and_no_file", a_folder_of_a_definition_gives_docker_no_program_and_no_file),
            case("a_plan_says_what_a_start_interrupts", a_plan_says_what_a_start_interrupts),
            case("a_change_is_not_announced_as_a_plan", a_change_is_not_announced_as_a_plan),
            case("an_unchanged_definition_is_said_once", an_unchanged_definition_is_said_once),
            case("a_tag_that_stays_is_told", a_tag_that_stays_is_told),
        ],
        filters,
    )
}

const IMAGE_ID: &str = "sha256:5555555555555555555555555555555555555555555555555555555555555555";
/// Values of build.secrets, secretEnv and build.args.
const SECRETS: [&str; 2] = ["canary-of-a-build-secret", "canary-of-a-service-secret"];
const ARGUMENT: &str = "canary of an argument";
const BUILD: &str = "context: ., args: {NPM_TOKEN: canary of an argument, EMPTY: \"\"}, secrets: [BUILD_KEY]";
const TIMEOUT: Duration = Duration::from_secs(60);

struct Home {
    directory: TempDir,
    _docker: Owner,
}

impl Home {
    fn new() -> Self {
        let directory = TempDir::new("hamn-build-");
        let home = directory.path();
        services::install_launchctl(home);
        let created = api_fixtures::run(&mut command(home, &["vm", "create", "--profile", "default", "--yes"]), None, TIMEOUT);
        assert!(created.success(), "{created:?}");
        let docker = home.join(".hamn/default");
        private_file(&docker.join("state.json"), &json!({"state": "running", "ip": "192.0.2.1", "started_at": 1}).to_string());
        private_directory(&home.join("docker/calls"));
        // Every call in a file of its own: its arguments a line each, and its
        // environment. Calls do not overlap.
        script(&home.join("bin/docker"), &format!(
            "D='{0}/docker'\nN=$(ls \"$D/calls\" | wc -l | tr -d ' ')\nN=$(printf %03d \"$N\")\n\
             printf '%s\\n' \"$@\" > \"$D/calls/$N\"\nenv > \"$D/$N.env\"\npwd -P > \"$D/$N.cwd\"\n\
             case \"$1 $2 $*\" in\n\
             'buildx version '*) [ -e \"$D/no-buildx\" ] || exit 0; echo \"docker: 'buildx' is not a docker command.\" >&2; exit 1;;\n\
             *' --call check,format=json '*) [ -e \"$D/check\" ] && . \"$D/check\"; echo '{{\"warnings\":null,\"sources\":[]}}';;\n\
             'buildx build '*) [ -e \"$D/build\" ] && . \"$D/build\"; exit 0;;\n\
             'image inspect '*RepoTags*) for tag; do :; done; echo \"$tag\"; [ -e \"$D/names\" ] && cat \"$D/names\"; exit 0;;\n\
             'image inspect '*) echo {IMAGE_ID};;\n\
             'image ls '*) [ -e \"$D/earlier\" ] && cat \"$D/earlier\"; exit 0;;\n\
             'image rm '*) [ -e \"$D/rm\" ] && . \"$D/rm\"; exit 0;;\n\
             *) echo \"unexpected: $*\" >&2; exit 99;;\nesac\n", home.display()));
        // The master is there, the image is described, and its disk is empty.
        let mut disk = b"hamndsk1".to_vec();
        disk.extend((1u64 << 30).to_be_bytes());
        disk.extend(u64::MAX.to_be_bytes());
        disk.extend(Sha256::digest(&disk).to_vec());
        fs::write(home.join("docker/disk"), disk).unwrap();
        private_file(&home.join("docker/image"), &json!({"id": IMAGE_ID, "os": "linux", "architecture": "arm64",
            "config": {"Cmd": ["/server"]}}).to_string());
        script(&home.join("bin/ssh"), &format!(
            "D='{0}/docker'\nprintf '%s\\n' \"$*\" >> \"$D/ssh\"\ncase \"$*\" in\n*' -O '*) exit 0;;\n\
             *systemd-run*) [ -e \"$D/convert\" ] && . \"$D/convert\"; exec cat \"$D/disk\";;\n*'docker image inspect'*) exec cat \"$D/image\";;\nesac\n", home.display()));
        private_directory(&home.join("app"));
        fs::write(home.join("app/Dockerfile"), "FROM scratch\n").unwrap();
        let owner = Owner::start(&docker, "running", Value::Null);
        Self { directory, _docker: owner }
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    /// What the script does at `step` ("build", "check", "rm", and "convert"
    /// for the one of SSH) before its own answer.
    fn at(&self, step: &str, script: &str) {
        fs::write(self.path().join("docker").join(step), script).unwrap();
    }

    fn definition(&self, name: &str, image: &str) -> String {
        let file = self.path().join(format!("app/{name}.yaml"));
        fs::write(&file, format!("apiVersion: hamn/v1\nkind: Service\nmetadata: {{name: {name}}}\nspec:\n  \
            image: {{profile: default, {image}}}\n  port: 8080\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n  \
            secretEnv: [SERVICE_KEY]\n")).unwrap();
        file.to_str().unwrap().to_owned()
    }

    fn command(&self, name: &str, image: &str, extra: &[&str]) -> Command {
        let file = self.definition(name, image);
        let mut command = command(self.path(), &[&["vm", "apply", "--profile", name, "--file", &file][..], extra].concat());
        command.env("BUILD_KEY", SECRETS[0]).env("SERVICE_KEY", SECRETS[1]);
        command
    }

    /// Runs the command and looks for canaries in all that it left but the
    /// stored definition of the service and what the scripts wrote down.
    fn run(&self, command: &mut Command) -> Value {
        self.checked(api_fixtures::run(command, None, TIMEOUT))
    }

    fn checked(&self, result: Completed) -> Value {
        for canary in SECRETS.iter().chain([&ARGUMENT]) {
            assert!(!result.stdout.contains(canary) && !result.stderr.contains(canary), "{canary}: {result:?}");
            for file in files(&self.path().join(".hamn")) {
                // The file that only its owner reads has the definition and
                // the values of secretEnv.
                let stored = file.ends_with("config.yaml") && canary != &SECRETS[0];
                assert!(stored || !holds(&file, canary), "{canary} is in {}", file.display());
            }
        }
        // Other users of this Mac can see a command line.
        for call in self.calls() {
            assert!(!SECRETS.iter().any(|canary| call.join("\n").contains(canary)), "{call:?}");
        }
        result.json()
    }

    fn apply(&self, name: &str) -> Value {
        self.run(&mut self.command(name, &format!("build: {{{BUILD}}}"), &["--yes"]))
    }

    /// The arguments of every call of the Docker CLI, in order.
    fn calls(&self) -> Vec<Vec<String>> {
        let mut files = files(&self.path().join("docker/calls"));
        files.sort();
        files.iter().map(|file| fs::read_to_string(file).unwrap().lines().map(str::to_owned).collect()).collect()
    }

    fn forget_calls(&self) {
        for file in files(&self.path().join("docker/calls")) {
            fs::remove_file(file).unwrap();
        }
    }

    fn environment(&self, call: usize) -> BTreeMap<String, String> {
        fs::read_to_string(self.path().join(format!("docker/{call:03}.env"))).unwrap().lines()
            .filter_map(|line| line.split_once('=')).map(|(name, value)| (name.to_owned(), value.to_owned())).collect()
    }

    fn working_directory(&self, call: usize) -> String {
        fs::read_to_string(self.path().join(format!("docker/{call:03}.cwd"))).unwrap().trim().to_owned()
    }

    /// The tag of the build, which has to be removed by the last call.
    fn removed_tag(&self) -> String {
        let calls = self.calls();
        let build = calls.iter().find(|call| call[1] == "build").unwrap_or_else(|| panic!("no build: {calls:?}"));
        let tag = build[build.iter().position(|word| word == "--tag").unwrap() + 1].clone();
        assert_eq!(calls.last().unwrap(), &["image", "rm", &tag], "{calls:?}");
        tag
    }

    fn stored(&self, name: &str) -> bool {
        self.path().join(".hamn").join(name).join("config.yaml").exists()
    }
}

fn command(home: &Path, arguments: &[&str]) -> Command {
    let mut command = Command::new(hamn());
    command.arg("--headless").args(arguments).current_dir(home).env_clear().env("HOME", home)
        .env("PATH", format!("{}/bin:/usr/bin:/bin", home.display()));
    command
}

fn script(path: &Path, text: &str) {
    private_file(path, &format!("#!/bin/sh\n{text}"));
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn files(directory: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        match fs::symlink_metadata(&path).unwrap() {
            metadata if metadata.is_dir() => found.extend(files(&path)),
            metadata if metadata.is_file() => found.push(path),
            _ => {}
        }
    }
    found
}

/// A disk is a sparse GiB without a value of this Mac.
fn holds(file: &Path, text: &str) -> bool {
    let small = fs::metadata(file).unwrap().len() < 16 << 20;
    small && fs::read(file).unwrap().windows(text.len()).any(|part| part == text.as_bytes())
}

fn failed<'a>(value: &'a Value, code: &str, reason: &str) -> &'a Value {
    assert!(value["ok"] == false && value["error"]["code"] == code, "{value}");
    assert!(value["error"]["message"].as_str().unwrap().contains(reason), "{reason}: {value}");
    &value["error"]["details"]
}

/// Whether a process is there; one that ended but has no parent any more is
/// reaped by launchd soon.
fn gone(pid: i32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    // SAFETY: signal 0 only asks.
    while unsafe { libc::kill(pid, 0) } == 0 {
        assert!(Instant::now() < deadline, "process {pid} is still there");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn a_built_image_becomes_the_service() {
    let home = Home::new();
    home.at("build", "echo '#1 building' >&2\n");
    let mut command = home.command("web", &format!("build: {{{BUILD}}}"), &["--yes"]);
    let result = api_fixtures::run(&mut command, None, TIMEOUT);
    assert!(result.stderr.contains("Building the image in the Docker VM default\n#1 building\n"), "{result:?}");
    assert!(!result.stderr.contains("would be"), "a plan is announced as a change: {result:?}");
    let value = home.checked(result);
    assert!(value["ok"] == true && value["data"]["action"] == "create", "{value}");
    let calls = home.calls();
    let context = home.path().canonicalize().unwrap().join("app");
    let context = context.to_str().unwrap();
    let tag = home.removed_tag();
    assert!(tag.starts_with("hamn.invalid/build:") && tag.len() == "hamn.invalid/build:".len() + 32, "{tag}");
    assert_eq!(calls[0], ["buildx", "version"]);
    // The arguments of the build come in the order of their names or as they
    // are written; each has its own flag.
    let dockerfile = format!("{context}/Dockerfile");
    // What was there is not Hamn's to remove, with or without a name: it can
    // lose its name during the build.
    assert_eq!(calls[1], ["image", "ls", "--all", "--no-trunc", "--filter", "label=dev.hamn.build=1", "--format", "{{.ID}}"]);
    assert_eq!(calls[2][..9], ["buildx", "build", "--builder", "default", "--platform", "linux/arm64", "--progress", "plain", "--file"]);
    assert_eq!(calls[2][9], dockerfile);
    let mut flags: Vec<_> = calls[2][10..14].chunks(2).map(|pair| pair.join(" ")).collect();
    flags.sort();
    assert_eq!(flags, ["--build-arg EMPTY=".to_owned(), format!("--build-arg NPM_TOKEN={ARGUMENT}")]);
    // The label is always the same, and makes the image another one than the
    // user's of the same files, unless those are built from an image of Hamn's.
    assert_eq!(calls[2][14..], ["--load", "--provenance=false", "--sbom=false", "--label", "dev.hamn.build=1", "--tag", &tag,
        "--secret", "id=BUILD_KEY,env=HAMN_BUILD_SECRET_0", "--", context]);
    assert_eq!(calls[3], ["image", "inspect", "--format", "{{.Id}}", &tag]);
    assert_eq!(calls.len(), 5, "{calls:?}");
    // The core worked with that image and stored it.
    assert!(fs::read_to_string(home.path().join("docker/ssh")).unwrap().contains(IMAGE_ID));
    assert!(holds(&home.path().join(".hamn/web/config.yaml"), IMAGE_ID));
    // Building the same again changes nothing, and is built all the same: only
    // Docker knows whether the files of the context changed.
    let again = home.apply("web");
    assert!(again["data"]["action"] == "none" && home.calls().len() == 10, "{again}");
    // Which a dry run cannot know, and says so on both of its streams.
    const UNKNOWN: &str = "the definition is unchanged; whether the service is replaced is known only after the build";
    let planned = api_fixtures::run(&mut home.command("web", &format!("build: {{{BUILD}}}"), &["--dry-run"]), None, TIMEOUT);
    assert!(planned.stderr.contains(&format!("service web: {UNKNOWN}\n")) && !planned.stderr.contains(": unchanged"), "{planned:?}");
    let planned = home.checked(planned);
    assert!(planned["data"]["action"] == "unknown" && planned["data"]["warnings"][0] == UNKNOWN, "{planned}");
}

/// Requirement 12.17. Docker knows an image by its contents, and one that the user
/// built of the same files from an image of Hamn's has the label too. Without a
/// name of its own at the end it would go with the tag of the build.
fn an_image_of_the_user_without_a_name_is_not_removed() {
    let home = Home::new();
    let there = home.path().join("docker/earlier");
    let removed = |home: &Home| home.calls().iter().any(|call| call[1] == "rm");
    fs::write(&there, format!("sha256:{}\n{IMAGE_ID}\n", "0".repeat(64))).unwrap();
    let value = home.apply("web");
    assert_eq!(value["ok"], true, "{value}");
    let warnings = value["data"]["warnings"].to_string();
    assert!(warnings.contains("the temporary tag hamn.invalid/build:") && warnings.contains("was there before, has no other name and would go with it"), "{value}");
    assert!(!removed(&home), "{:?}", home.calls());
    // Also when the build had an image and failed all the same.
    home.forget_calls();
    home.at("build", "echo 'ERROR: late' >&2\nexit 1\n");
    failed(&home.apply("web"), "operationFailed", "the image was not built: late");
    assert!(!removed(&home), "{:?}", home.calls());
    // With another name it stays without the tag.
    home.forget_calls();
    home.at("build", "");
    home.at("names", "mine:1\n");
    assert!(home.apply("web")["data"].get("warnings").is_none());
    home.removed_tag();
    fs::remove_file(home.path().join("docker/names")).unwrap();
    // Another one is no reason to keep the tag.
    home.forget_calls();
    fs::write(there, format!("sha256:{}\n", "0".repeat(64))).unwrap();
    assert!(home.apply("web")["data"].get("warnings").is_none());
    home.removed_tag();
}

/// Whoever reads that a build failed wonders about the version that runs.
fn a_failed_build_says_that_the_service_stays() {
    let home = Home::new();
    assert_eq!(home.apply("web")["ok"], true);
    home.at("build", "echo 'ERROR: no such step' >&2\nexit 1\n");
    let details = failed(&home.apply("web"), "operationFailed", "the image was not built: no such step; service web was not changed").clone();
    assert!(details["rolledBack"].is_null() && details["previousRunning"].is_null(), "{details}");
    // Regression: the last progress line was the reason when docker was killed.
    home.at("build", "echo '#6 DONE 0.2s' >&2\nkill -KILL $$\n");
    let details = failed(&home.apply("web"), "operationFailed", "the image was not built: docker ended with signal: 9 (SIGKILL); service web was not changed").clone();
    assert_eq!(details["output"], json!(["#6 DONE 0.2s"]));
    home.at("build", "echo 'ERROR: no such step' >&2\nexit 1\n");
    let fresh = home.apply("fresh");
    assert!(!failed(&fresh, "operationFailed", "no such step").is_null() && !fresh["error"]["message"].as_str().unwrap().contains("was not changed"), "{fresh}");
}

fn the_build_knows_one_docker_and_no_other() {
    let home = Home::new();
    let mut command = home.command("web", &format!("build: {{{BUILD}}}"), &["--yes"]);
    for (name, value) in [("DOCKER_HOST", "tcp://elsewhere:1"), ("DOCKER_CONTEXT", "elsewhere"), ("BUILDX_BUILDER", "elsewhere"),
        ("DOCKER_TLS_VERIFY", "1"), ("DOCKER_CERT_PATH", "/elsewhere"), ("DOCKER_DEFAULT_PLATFORM", "linux/amd64"),
        ("DOCKER_API_VERSION", "1.0"), ("DOCKER_CONFIG", "/a/registry/login"), ("NPM_TOKEN", "of this environment")] {
        command.env(name, value);
    }
    let value = home.run(&mut command);
    assert_eq!(value["ok"], true, "{value}");
    let socket = home.path().join(".hamn/default/docker.sock");
    for call in 0..home.calls().len() {
        let environment = home.environment(call);
        let host = environment["DOCKER_HOST"].strip_prefix("unix://").unwrap();
        assert_eq!(Path::new(host).file_name(), socket.file_name(), "{host}");
        assert_eq!(Path::new(host).parent().unwrap().canonicalize().unwrap(), socket.parent().unwrap().canonicalize().unwrap());
        // Registry logins of the user stay.
        assert_eq!(environment["DOCKER_CONFIG"], "/a/registry/login");
        for name in ["DOCKER_CONTEXT", "BUILDX_BUILDER", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH", "DOCKER_DEFAULT_PLATFORM", "DOCKER_API_VERSION"] {
            assert!(!environment.contains_key(name), "{name}: call {call}");
        }
    }
    let build = home.environment(2);
    assert!(build["HAMN_BUILD_SECRET_0"] == SECRETS[0] && build["NPM_TOKEN"] == "of this environment" && !build.contains_key("EMPTY"));
}

/// A definition can come from elsewhere. A variable of its choice could make
/// the docker command, which runs on this Mac, load a library or start a
/// program. (The shell of the script never shows a DYLD_ variable; its
/// absence from the command line is what tells.)
fn no_name_of_a_definition_reaches_the_docker_command() {
    let home = Home::new();
    for (names, secret) in [(["DYLD_INSERT_LIBRARIES", "GIT_SSH_COMMAND"], "SSH_ASKPASS"), (["PATH", "DOCKER_HOST"], "DOCKER_CONTEXT")] {
        for extra in ["--dry-run", "--yes"] {
            home.forget_calls();
            let build = format!("build: {{context: ., args: {{{}: /nowhere, {}: /nowhere}}, secrets: [{secret}]}}", names[0], names[1]);
            let value = home.run(home.command("web", &build, &[extra]).env(secret, SECRETS[0]));
            assert_eq!(value["ok"], true, "{value}");
            let at = if extra == "--yes" { 2 } else { 1 };
            let build = &home.calls()[at];
            for name in names {
                assert!(build.contains(&format!("{name}=/nowhere")), "{name}: {build:?}");
            }
            let (before, mut during) = (home.environment(0), home.environment(at));
            let given = during.remove("HAMN_BUILD_SECRET_0");
            assert_eq!(given.as_deref(), (extra == "--yes").then_some(SECRETS[0]));
            assert_eq!(during, before, "{names:?} {extra}");
        }
    }
}

fn what_is_missing_is_said_before_anything_runs() {
    let home = Home::new();
    let image = |build: &str| format!("build: {{context: ., {build}}}");
    for (build, reason) in [
        ("secrets: [ABSENT, BUILD_KEY, ABSENT_TOO]", "the environment of vm apply has no ABSENT, ABSENT_TOO"),
        ("args: {ABSENT: x}, secrets: [ABSENT]", "the environment of vm apply has no ABSENT"),
    ] {
        for extra in ["--yes", "--dry-run"] {
            let value = home.run(&mut home.command("web", &image(build), &[extra]));
            let details = failed(&value, "invalidRequest", reason);
            assert!(details["stage"] == "build" && details["rolledBack"].is_null(), "{extra}: {value}");
        }
    }
    // The paths are for the core, which refuses them in its dry run.
    for extra in ["--yes", "--dry-run"] {
        let value = home.run(&mut home.command("web", "build: {context: ..}", &[extra]));
        assert_eq!(failed(&value, "invalidRequest", "spec.image.build.context")["stage"], "definition", "{extra}: {value}");
    }
    assert!(home.calls().is_empty() && !home.stored("web"));

    home.at("no-buildx", "");
    let value = home.apply("web");
    let details = failed(&value, "cliUnavailable", "needs the buildx plugin of the Docker CLI: docker: 'buildx' is not a docker command.");
    assert!(details["stage"] == "build" && details["rolledBack"].is_null() && details["previousRunning"].is_null(), "{value}");
    assert_eq!(home.calls().len(), 1);
    fs::remove_file(home.path().join("bin/docker")).unwrap();
    failed(&home.apply("web"), "cliUnavailable", "docker: not found on PATH");
    // A VM that does not run is not started.
    let state = home.path().join(".hamn/other");
    let created = api_fixtures::run(&mut command(home.path(), &["vm", "create", "--profile", "other", "--yes"]), None, TIMEOUT);
    assert!(created.success(), "{created:?}");
    let file = home.definition("web", &image("args: {}"));
    let text = fs::read_to_string(&file).unwrap();
    for (profile, reason) in [("other", "is stopped; start it with: hamn --headless vm start --profile other --yes"), ("nobody", "nobody")] {
        fs::write(&file, text.replace("profile: default", &format!("profile: {profile}"))).unwrap();
        let mut command = command(home.path(), &["vm", "apply", "--profile", "web", "--file", &file, "--yes"]);
        failed(&home.run(command.env("SERVICE_KEY", SECRETS[1])), "dockerUnavailable", reason);
    }
    assert!(!state.join("vmrun.pid").exists() && !home.stored("web"));
}

fn a_failed_build_shows_its_end_without_secrets() {
    let home = Home::new();
    // Secrets at the start, at the end, twice, at the place where a long line
    // is cut, and in the reason; and a line that would change a terminal.
    home.at("build", "i=0; while [ $i -lt 80 ]; do echo \"#7 step $i\" >&2; i=$((i+1)); done\n\
        echo \"$BUILD_KEY and $SERVICE_KEY$SERVICE_KEY\" >&2\n\
        printf '%04090d%s\\n' 0 \"$BUILD_KEY\" >&2\n\
        printf '\\033[31mred\\033[0m\\n' >&2\n\
        echo \"ERROR: failed to build: failed to solve: process \\\"use $BUILD_KEY\\\" did not complete\" >&2\nexit 1\n");
    let result = api_fixtures::run(&mut home.command("web", &format!("build: {{{BUILD}}}"), &["--yes"]), None, TIMEOUT);
    assert!(!result.stderr.contains('\x1b') && result.stderr.contains("#7 step 0\n"), "{result:?}");
    let value = home.checked(result);
    let details = failed(&value, "operationFailed", "the image was not built: process \"use [redacted]\" did not complete");
    assert!(details["stage"] == "build" && details["rolledBack"].is_null() && details["previousRunning"].is_null(), "{details}");
    let output: Vec<_> = details["output"].as_array().unwrap().iter().map(|line| line.as_str().unwrap()).collect();
    assert_eq!(output.len(), 50);
    assert_eq!(output[45], "#7 step 79");
    assert_eq!(output[46], "[redacted] and [redacted]");
    assert_eq!(output[47], format!("{}[redacted]", "0".repeat(4090)));
    assert_eq!(output[48], "[31mred[0m");
    home.removed_tag();
    assert!(!home.stored("web"));
    // An image that the core refuses is not left behind either.
    home.at("build", "");
    home.forget_calls();
    private_file(&home.path().join("docker/image"), &json!({"id": IMAGE_ID, "os": "linux", "architecture": "amd64", "config": {}}).to_string());
    let value = home.apply("web");
    assert_eq!(failed(&value, "operationFailed", "a service needs linux/arm64")["stage"], "convert", "{value}");
    home.removed_tag();
}

fn a_secret_of_several_lines_is_hidden_line_by_line() {
    let home = Home::new();
    // As Docker prints the output of a step, and then its end once more.
    home.at("build", "for of in \"$BUILD_KEY\" \"$SERVICE_KEY\"; do printf 'key: %s\\n' \"$of\" | sed 's/^/#7 0.406 /' >&2; done\n\
        printf '%s\\n' \"$BUILD_KEY\" | sed 's/^/0.406 /' >&2\nexit 1\n");
    let mut command = home.command("web", "build: {context: ., secrets: [BUILD_KEY]}", &["--yes"]);
    let result = api_fixtures::run(command.env("BUILD_KEY", "pin 12\nxyz789").env("SERVICE_KEY", "{\n  \"id\": 7\n}"), None, TIMEOUT);
    for part in ["pin 12", "xyz789", "\"id\": 7"] {
        assert!(!result.stdout.contains(part) && !result.stderr.contains(part), "{part}: {result:?}");
    }
    let output = failed(&result.json(), "operationFailed", "the image was not built")["output"].clone();
    // A bracket is no secret.
    assert_eq!(output, json!(["#7 0.406 key: [redacted]", "#7 0.406 [redacted]", "#7 0.406 key: {", "#7 0.406   [redacted]", "#7 0.406 }",
        "0.406 [redacted]", "0.406 [redacted]"]));
}

fn a_change_during_the_build_is_refused() {
    let home = Home::new();
    home.at("build", &format!("echo '  idleSeconds: 60' >> '{}/app/web.yaml'\n", home.path().display()));
    failed(&home.apply("web"), "conflict", "");
    home.removed_tag();
    assert!(!home.stored("web"));
    // Another command made the service while this one was building.
    home.at("build", &format!("[ -e '{0}/.hamn/web/config.yaml' ] || SERVICE_KEY=other '{1}' --headless vm apply --profile web \
        --file '{0}/app/other.yaml' --yes >&2\n", home.path().display(), hamn().display()));
    let other = home.definition("web", "reference: nginx");
    fs::rename(other, home.path().join("app/other.yaml")).unwrap();
    home.forget_calls();
    let result = api_fixtures::run(&mut home.command("web", "build: {context: .}", &["--yes"]), None, TIMEOUT);
    // It did, although the first command was at work: a build holds no lock.
    assert!(home.stored("web"), "{result:?}");
    failed(&result.json(), "conflict", "");
    home.removed_tag();
}

/// Starts the command, and returns it with the process IDs that the script of
/// the build prints once it is at work.
fn building(command: &mut Command) -> (Child, BufReader<std::process::ChildStderr>, Vec<i32>) {
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut stderr = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    // Ends with the command, which has a time limit.
    while stderr.read_line(&mut line).unwrap() > 0 {
        if let Some(pids) = line.trim().strip_prefix("at work ") {
            let pids = pids.split(' ').map(|pid| pid.parse().unwrap()).collect();
            return (child, stderr, pids);
        }
        line.clear();
    }
    panic!("the build did not begin: {:?}", child.wait_with_output());
}

fn finish(home: &Home, mut child: Child, mut stderr: BufReader<std::process::ChildStderr>) -> Value {
    let output = api_fixtures::communicate(&mut child, TIMEOUT).unwrap_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        panic!("vm apply does not end")
    });
    let mut rest = String::new();
    stderr.read_to_string(&mut rest).unwrap();
    home.checked(Completed { status: output.status, stdout: String::from_utf8(output.stdout).unwrap(), stderr: rest })
}

fn a_cancelled_build_ends_completely() {
    let home = Home::new();
    // As buildx does, it ends at SIGTERM after it said so.
    home.at("build", "trap 'echo CANCELED >&2; kill $!; exit 130' TERM\nsleep 1000 &\necho \"at work $$ $!\" >&2\nwait\n");
    let (child, stderr, pids) = building(&mut home.command("web", &format!("build: {{{BUILD}}}"), &["--yes"]));
    // SAFETY: the child is not reaped yet, so the ID is its own.
    assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
    let value = finish(&home, child, stderr);
    let details = failed(&value, "cancelled", "the service is as it was");
    assert!(details["stage"] == "build" && details["rolledBack"].is_null(), "{value}");
    assert_eq!(details["output"].as_array().unwrap().last().unwrap(), "CANCELED", "{value}");
    pids.into_iter().for_each(gone);
    home.removed_tag();
    assert!(!home.stored("web"));
}

/// As buildx, ends at SIGTERM; its work is a process of its own.
const LONG_BUILD: &str = "trap 'kill $!; exit 130' TERM\nsleep 1000 &\n";

/// Ends the program that runs in a terminal of its own as the terminal does
/// when it goes: SIGHUP for its process group.
fn hang_up(child: &Child) {
    pty::kill_group(child.id(), libc::SIGHUP);
}

fn a_closed_terminal_leaves_no_build_and_no_tag() {
    let home = Home::new();
    home.at("build", &format!("{LONG_BUILD}echo \"at work $$ $!\" >&2\nwait\n"));
    let (child, stderr, pids) = building(with_hangup(&mut home.command("web", &format!("build: {{{BUILD}}}"), &["--yes"]), libc::SIG_DFL).process_group(0));
    hang_up(&child);
    let value = finish(&home, child, stderr);
    assert_eq!(failed(&value, "cancelled", "the service is as it was")["stage"], "build", "{value}");
    pids.into_iter().for_each(gone);
    home.removed_tag();
    // The image is there and is being converted, by the worker.
    home.forget_calls();
    let notice = pty::fifo(&home.path().join("docker/notice"));
    home.at("build", "echo 'at work 1' >&2\n");
    home.at("convert", "echo $$ > \"$D/notice\"\nexec sleep 1000\n");
    let (child, stderr, _) = building(with_hangup(&mut home.command("web", &format!("build: {{{BUILD}}}"), &["--yes"]), libc::SIG_DFL).process_group(0));
    assert!(!pty::readable(&[notice.as_raw_fd()], TIMEOUT).is_empty(), "nothing is converted");
    let converting = String::from_utf8(pty::read_some(notice.as_raw_fd())).unwrap();
    hang_up(&child);
    let value = finish(&home, child, stderr);
    assert_eq!(failed(&value, "cancelled", "")["stage"], "convert", "{value}");
    gone(converting.trim().parse().unwrap());
    home.removed_tag();
    assert!(!home.stored("web"));
}

/// Starts the command with SIGHUP ignored, as nohup does, or as a terminal
/// does, whatever this suite was started with.
fn with_hangup(command: &mut Command, action: libc::sighandler_t) -> &mut Command {
    // SAFETY: signal is async-signal-safe, and only changes the child.
    unsafe {
        command.pre_exec(move || {
            libc::signal(libc::SIGHUP, action);
            Ok(())
        })
    }
}

fn a_build_goes_on_under_nohup() {
    let home = Home::new();
    home.at("build", "echo \"at work $$\" >&2\nwhile [ ! -e \"$D/go\" ]; do sleep 0.05; done\n");
    let mut command = home.command("web", &format!("build: {{{BUILD}}}"), &["--yes"]);
    with_hangup(&mut command, libc::SIG_IGN);
    let (child, stderr, _) = building(command.process_group(0));
    hang_up(&child);
    home.at("go", "");
    let value = finish(&home, child, stderr);
    assert!(value["ok"] == true && home.stored("web"), "{value}");
    // The same while the worker converts the image, which it does once for
    // every image: this one has a HOME that does not know it.
    let home = Home::new();
    let notice = pty::fifo(&home.path().join("docker/notice"));
    home.at("build", "echo 'at work 1' >&2\n");
    home.at("convert", "echo > \"$D/notice\"\nwhile [ ! -e \"$D/converted\" ]; do sleep 0.05; done\n");
    let mut command = home.command("web", &format!("build: {{{BUILD}}}"), &["--yes"]);
    with_hangup(&mut command, libc::SIG_IGN);
    let (child, stderr, _) = building(command.process_group(0));
    assert!(!pty::readable(&[notice.as_raw_fd()], TIMEOUT).is_empty(), "nothing is converted");
    hang_up(&child);
    home.at("converted", "");
    let value = finish(&home, child, stderr);
    assert!(value["ok"] == true && home.stored("web"), "{value}");
}

fn a_closed_terminal_of_the_tui_leaves_no_build_and_no_tag() {
    let home = Home::new();
    let notice = pty::fifo(&home.path().join("docker/notice"));
    home.at("build", &format!("{LONG_BUILD}echo \"$$ $!\" > \"$D/notice\"\nwait\n"));
    private_file(&home.path().join(".hamn/tui.json"), &json!({"version": 1, "defaultWorkspace": "kubernetes"}).to_string());
    let file = home.definition("web", &format!("build: {{{BUILD}}}"));
    let pty = Pty::open(32, 160);
    let mut command = Command::new(hamn());
    command.current_dir(home.path()).env_clear().env("HOME", home.path()).env("TERM", "xterm-256color")
        .env("PATH", format!("{}/bin:/usr/bin:/bin", home.path().display()))
        .env("BUILD_KEY", SECRETS[0]).env("SERVICE_KEY", SECRETS[1]);
    let mut child = pty.spawn(with_hangup(&mut command, libc::SIG_DFL));
    let mut screen = RatatuiScreen::new(32, 160);
    let deadline = Instant::now() + TIMEOUT;
    let mut pids = Vec::new();
    let mut keys = vec![("y = execute", "y".to_owned()), ("Kubernetes", format!(":vm apply --profile web --file {file} --start\r"))];
    while pids.is_empty() {
        let ready = pty::readable(&[pty.master.as_raw_fd(), notice.as_raw_fd()], deadline.saturating_duration_since(Instant::now()));
        assert!(!ready.is_empty(), "the build did not begin:\n{}", screen.text());
        if ready.contains(&notice.as_raw_fd()) {
            let line = String::from_utf8(pty::read_some(notice.as_raw_fd())).unwrap();
            pids = line.trim().split(' ').map(|pid| pid.parse().unwrap()).collect();
            continue;
        }
        screen.feed(&pty::read_some(pty.master.as_raw_fd()));
        if keys.last().is_some_and(|(shown, _)| screen.text().contains(shown)) {
            pty::write_all(pty.master.as_raw_fd(), keys.pop().unwrap().1.as_bytes());
        }
    }
    drop(pty);
    hang_up(&child);
    let status = api_fixtures::wait_until(&mut child, deadline).unwrap_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        panic!("the TUI does not end")
    });
    // It ended by itself, after the build and its tag.
    assert!(status.code().is_some(), "{status}");
    pids.into_iter().for_each(gone);
    home.removed_tag();
    assert!(!home.stored("web"));
}

fn a_build_that_ignores_the_time_limit_is_killed() {
    let home = Home::new();
    home.at("build", "trap '' TERM\nsleep 1000 &\necho \"at work $$ $!\" >&2\nwait\n");
    let (child, stderr, pids) = building(&mut home.command("web", &format!("build: {{{BUILD}}}"), &["--yes", "--timeout", "4"]));
    let value = finish(&home, child, stderr);
    assert_eq!(failed(&value, "timeout", "the time limit of 4 s ended before anything was changed")["stage"], "build");
    pids.into_iter().for_each(gone);
    home.removed_tag();
    assert!(!home.stored("web"));
}

fn a_dry_run_tells_what_the_check_found() {
    let home = Home::new();
    let plan = |image: &str| {
        let value = home.run(&mut home.command("web", image, &["--dry-run"]));
        assert!(value["ok"] == true && !home.stored("web"), "{value}");
        value["data"].clone()
    };
    let build = format!("build: {{{BUILD}}}");
    let clean = plan(&build);
    assert_eq!(clean["buildCheck"], json!({"checked": true, "reason": null, "error": null, "warnings": [], "omittedWarnings": 0}), "{clean}");
    // A new service has no root disk that could be replaced.
    assert!(clean.get("warnings").is_none() && clean["rootDisk"] == "created" && clean["image"]["id"].is_null(), "{clean}");
    let mut names = clean["definition"]["image"]["build"]["args"].as_array().unwrap().clone();
    names.sort_by_key(ToString::to_string);
    assert_eq!(names, ["EMPTY", "NPM_TOKEN"]);
    // It builds nothing, and so needs no secret of the build and no tag.
    let calls = home.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls[1].windows(2).any(|pair| pair == ["--call", "check,format=json"]), "{calls:?}");
    assert!(!calls[1].iter().any(|word| word == "--tag" || word == "--load" || word == "--secret"), "{calls:?}");
    assert!(!home.environment(1).contains_key("DOCKER_CONTEXT"));
    // An answer with findings comes with a status of 1.
    home.at("check", "echo '{\"warnings\":[{\"ruleName\":\"FromAsCasing\",\"detail\":\"casing\",\"location\":{\"ranges\":[{\"start\":{\"line\":1}}]}}],\
        \"buildError\":{\"message\":\"unknown instruction: RNU\"},\"sources\":[{\"data\":\"RlJPTQ==\"}]}'\nexit 1\n");
    let found = plan(&build);
    assert_eq!(found["buildCheck"]["warnings"], json!([{"rule": "FromAsCasing", "message": "casing", "line": 1}]), "{found}");
    assert_eq!(found["warnings"], json!(["the build would fail: unknown instruction: RNU"]), "{found}");
    assert!(!found.to_string().contains("RlJPTQ"), "{found}");
    // Docker shows what an argument became, on either stream; run() looks for
    // the value.
    let argument = "NPM_TOKEN=$(printf '%s\\n' \"$@\" | sed -n 's/^NPM_TOKEN=//p')\n";
    home.at("check", &format!("{argument}{}", "echo '{\"warnings\":[{\"ruleName\":\"R\",\"detail\":\"stage '\"$NPM_TOKEN\"'\"}],\"buildError\":{\"message\":\"no \\\"'\"$NPM_TOKEN\"'\\\"\"}}'\nexit 1\n"));
    let shown = plan(&build);
    assert!(shown["buildCheck"]["error"]["message"] == "no \"[redacted]\"" && shown["warnings"] == json!(["the build would fail: no \"[redacted]\""])
        && shown["buildCheck"]["warnings"][0]["message"] == "stage [redacted]", "{shown}");
    home.at("check", &format!("{argument}echo \"ERROR: failed to parse $NPM_TOKEN\" >&2\nexit 1\n"));
    assert_eq!(plan(&build)["buildCheck"]["reason"], "failed to parse [redacted]");
    // No answer, and no buildx, are no reason to fail.
    home.at("check", "echo \"ERROR: failed to build: no route with $BUILD_KEY$SERVICE_KEY\" >&2\nexit 1\n");
    let failed = plan(&build);
    assert!(failed["buildCheck"]["checked"] == false && failed["buildCheck"]["reason"] == "no route with [redacted]", "{failed}");
    home.at("no-buildx", "");
    let without = plan(&build);
    assert!(without["buildCheck"]["reason"].as_str().unwrap().contains("buildx plugin"), "{without}");
    // An image that is there is looked at by the core alone.
    home.forget_calls();
    let known = plan("reference: nginx");
    assert!(known["image"] == json!({"id": IMAGE_ID, "checked": true, "reason": null}) && known.get("buildCheck").is_none(), "{known}");
    let value = home.run(&mut home.command("web", "reference: nginx", &["--yes"]));
    assert_eq!(value["ok"], true, "{value}");
    let value = home.run(&mut home.command("web", "reference: nginx", &["--dry-run"]));
    let same = &value["data"];
    assert!(same["action"] == "none" && same["rootDisk"] == "kept" && same.get("warnings").is_none(), "{same}");
    assert!(home.calls().is_empty());
    // Whether a build makes another image, only the build can tell.
    let value = home.run(&mut home.command("web", &build, &["--dry-run"]));
    assert!(value["data"]["rootDisk"] == "unknown"
        && value["data"]["warnings"][0].as_str().unwrap().contains("if the build makes another image"), "{value}");
}

/// The plan came from the core already, and the check is an extra.
fn a_check_that_does_not_stop_keeps_the_plan() {
    let home = Home::new();
    home.at("check", "trap '' TERM\nsleep 1000 &\necho \"$$ $!\" > \"$D/pids\"\nwait\n");
    let value = home.run(&mut home.command("web", "build: {context: .}", &["--dry-run", "--timeout", "5"]));
    assert!(value["ok"] == true && value["data"]["action"] == "create" && value["data"]["buildCheck"]["checked"] == false, "{value}");
    assert!(value["data"]["buildCheck"]["reason"].as_str().unwrap().starts_with("the check did not end within "), "{value}");
    let pids = fs::read_to_string(home.path().join("docker/pids")).expect("the check began");
    pids.trim().split(' ').for_each(|pid| gone(pid.parse().unwrap()));
}

/// buildx runs git in the context unless both variables say no, a build policy
/// reads files from where docker works, and so does a relative PATH.
fn a_folder_of_a_definition_gives_docker_no_program_and_no_file() {
    let home = Home::new();
    // The user is in the folder of a definition from elsewhere.
    let folder = home.path().join("app");
    let planted = home.path().join("planted");
    for name in ["docker", "git"] {
        script(&folder.join(name), &format!("echo \"$0\" >> '{}'\nexit 1\n", planted.display()));
    }
    let path = format!(".:{}/bin:/usr/bin:/bin", home.path().display());
    for given in [&[][..], &[("BUILDX_GIT_INFO", "1"), ("BUILDX_GIT_LABELS", "full")]] {
        for extra in ["--dry-run", "--yes"] {
            home.forget_calls();
            let mut command = home.command("web", "build: {context: .}", &[extra]);
            command.current_dir(&folder).env("PATH", &path).env("DOCKER_CONFIG", "login").env("BUILDX_CONFIG", "../buildx").envs(given.iter().copied());
            let value = home.run(&mut command);
            assert_eq!(value["ok"], true, "{value}");
            assert_eq!(home.calls().len(), if extra == "--yes" { 5 } else { 2 });
            for call in 0..home.calls().len() {
                assert_eq!(home.working_directory(call), "/private/var/empty", "{extra}: call {call}");
                let environment = home.environment(call);
                assert!(environment["BUILDX_GIT_INFO"] == "0" && environment["BUILDX_GIT_LABELS"] == "0", "{extra}: call {call}");
                // The user meant folders of the place where hamn was started.
                for (name, place) in [("DOCKER_CONFIG", "app/login"), ("BUILDX_CONFIG", "app/../buildx")] {
                    let folder = Path::new(&environment[name]);
                    assert!(folder.is_absolute() && folder.ends_with(place), "{name}: {folder:?}");
                }
            }
            assert!(!planted.exists(), "a program of the definition ran: {}", fs::read_to_string(&planted).unwrap());
        }
    }
}

fn a_plan_says_what_a_start_interrupts() {
    let home = Home::new();
    let applied = home.run(&mut home.command("web", "reference: nginx", &["--yes"]));
    assert_eq!(applied["ok"], true, "{applied}");
    let plan = |image: &str| home.run(&mut home.command("web", image, &["--dry-run"]))["data"].clone();
    let said = |plan: &Value| plan["warnings"].as_array().into_iter().flatten().filter_map(Value::as_str)
        .find(|text| text.contains("--start stops")).map(str::to_owned);
    assert_eq!(said(&plan("build: {context: .}")), None);
    // Registered: a connection would wake it.
    private_file(&home.path().join("registered/web"), "");
    assert_eq!(said(&plan("reference: nginx")), None);
    let text = said(&plan("build: {context: .}")).expect("the interruption is told");
    assert!(text.starts_with("the service is asleep: "), "{text}");
    // The core refuses a start without the time for the way back, and names it.
    let refused = home.run(&mut home.command("web", "build: {context: .}", &["--start", "--yes", "--timeout", "60"]));
    let message = refused["error"]["message"].as_str().unwrap_or_else(|| panic!("{refused}"));
    let seconds = message.split("can take ").nth(1).and_then(|rest| rest.split(' ').next()).unwrap_or_else(|| panic!("{refused}"));
    assert!(text.contains(&format!("up to {seconds} s ")), "{seconds}: {text}");
}

/// Regression: a real apply looked first, and told what it saw as a dry run.
/// The time limit is enough for the core; launchctl, a script, starts nothing,
/// so that the command ends at once after the change.
fn a_change_is_not_announced_as_a_plan() {
    let home = Home::new();
    for (name, image) in [("web", "reference: nginx"), ("built", "build: {context: .}")] {
        let said = said_at_a_start(&home, name, image);
        assert!(!said.contains("would be") && said.matches(&format!("service {name}: created\n")).count() == 1, "{said}");
    }
}

/// The same look, at a definition that is stored as it is.
fn an_unchanged_definition_is_said_once() {
    let home = Home::new();
    for (name, image) in [("web", "reference: nginx"), ("built", "build: {context: .}")] {
        let stored = home.run(&mut home.command(name, image, &["--yes"]));
        assert_eq!(stored["ok"], true, "{stored}");
        let said = said_at_a_start(&home, name, image);
        assert_eq!(said.matches(": unchanged\n").count(), 1, "{said}");
    }
}

fn said_at_a_start(home: &Home, name: &str, image: &str) -> String {
    let result = api_fixtures::run(&mut home.command(name, image, &["--start", "--yes"]), None, TIMEOUT);
    assert!(failed(&result.json(), "operationFailed", "")["stage"] == "start", "{result:?}");
    result.stderr
}

fn a_tag_that_stays_is_told() {
    let home = Home::new();
    home.at("rm", "echo 'Error response from daemon: conflict: in use' >&2\nexit 1\n");
    let value = home.apply("web");
    assert!(value["ok"] == true && home.stored("web"), "{value}");
    let warning = value["data"]["warnings"][0].as_str().unwrap();
    assert!(warning.contains(&home.removed_tag()) && warning.contains("stays in the Docker VM default") && warning.contains("in use"), "{value}");
    // A failure tells it where it tells the progress.
    home.at("build", "exit 1\n");
    let result = api_fixtures::run(&mut home.command("web", "build: {context: .}", &["--yes"]), None, TIMEOUT);
    assert!(result.stderr.contains(" stays in the Docker VM default: ") && result.json()["ok"] == false, "{result:?}");
}
