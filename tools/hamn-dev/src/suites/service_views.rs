//! What the commands that only look tell about services, through the headless
//! contract of the real binary: `vm list`, `vm status`, `vm access`, `vm env`,
//! `vm logs`, `vm schema` and a Docker command. Each case has a HOME of its
//! own with stored services, a fake launchctl and a fake owner of a VM. The
//! C tests of host/service cover every state.
use crate::runner::{self, case};
use crate::support::api_fixtures;
use crate::support::services::{self, CANARIES, Owner, make_service, private_directory, private_file, record_result};
use crate::support::{hamn, tmp::TempDir};
use crate::suites::workspace_live::processes::{System, Table};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

pub fn main(filters: &[String]) -> ExitCode {
    runner::run(
        "service-views",
        "services are told as they are, without waking them, and have no Docker",
        vec![
            case("a_running_service_is_no_docker_vm_in_vm_access", a_running_service_is_no_docker_vm_in_vm_access),
            case("docker_profiles_look_the_same_beside_services", docker_profiles_look_the_same_beside_services),
            case("each_state_of_a_service_is_told", each_state_of_a_service_is_told),
            case("the_members_are_those_of_the_reference_file", the_members_are_those_of_the_reference_file),
            case("a_failed_service_says_what_was_wrong", a_failed_service_says_what_was_wrong),
            case("a_service_that_cannot_be_read_is_still_a_service", a_service_that_cannot_be_read_is_still_a_service),
            case("a_stop_that_worked_is_no_failure", a_stop_that_worked_is_no_failure),
            case("looking_neither_connects_nor_writes", looking_neither_connects_nor_writes),
            case("commands_that_need_docker_refuse_a_service", commands_that_need_docker_refuse_a_service),
            case("logs_are_the_last_lines_that_a_service_printed", logs_are_the_last_lines_that_a_service_printed),
            case("the_schema_needs_no_profile_and_its_example_is_accepted", the_schema_needs_no_profile_and_its_example_is_accepted),
            case("a_dry_run_shows_only_the_names_of_build_arguments", a_dry_run_shows_only_the_names_of_build_arguments),
            case("a_dry_run_says_what_a_change_would_lose", a_dry_run_says_what_a_change_would_lose),
        ],
        filters,
    )
}

struct Home {
    directory: TempDir,
}

impl Home {
    fn new() -> Self {
        let home = Self { directory: TempDir::new("hamn-views-") };
        services::install_launchctl(home.path());
        home
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn docker_profile(&self, name: &str) {
        self.succeeds(&["vm", "create", "--profile", name, "--yes"]);
    }

    fn register(&self, name: &str) {
        private_file(&self.path().join("registered").join(name), "");
    }

    fn run(&self, arguments: &[&str]) -> Value {
        let mut command = Command::new(hamn());
        command.arg("--headless").args(arguments).current_dir(self.path()).env("HOME", self.path())
            .env("PATH", format!("{}/bin:/usr/bin:/bin", self.path().display()));
        let result = api_fixtures::run(&mut command, None, Duration::from_secs(30));
        let value = result.json();
        assert_eq!(result.status.code(), Some(i32::from(value["ok"] != true)), "{result:?}");
        for canary in CANARIES {
            assert!(!result.stdout.contains(canary) && !result.stderr.contains(canary), "{canary}: {result:?}");
        }
        assert!(!result.stdout.contains('\x1b') && !result.stderr.contains('\x1b'), "{result:?}");
        value
    }

    fn succeeds(&self, arguments: &[&str]) -> Value {
        let value = self.run(arguments);
        assert_eq!(value["ok"], true, "{value}");
        value["data"].clone()
    }

    fn refused(&self, arguments: &[&str], code: &str, reason: &str) {
        let value = self.run(arguments);
        assert!(value["ok"] == false && value["error"]["code"] == code, "{value}");
        assert!(value["error"]["message"].as_str().unwrap().contains(reason), "{reason}: {value}");
    }

    fn row(&self, name: &str) -> Value {
        let rows = self.succeeds(&["vm", "list"]);
        rows.as_array().unwrap().iter().find(|row| row["name"] == name).unwrap_or_else(|| panic!("{rows}")).clone()
    }

    /// Every file below HOME with its size and time of change.
    fn listing(&self) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
        fn walk(directory: &Path, found: &mut Vec<(PathBuf, u64, std::time::SystemTime)>) {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                let metadata = fs::symlink_metadata(&path).unwrap();
                if metadata.is_dir() {
                    walk(&path, found);
                }
                found.push((path, metadata.len(), metadata.modified().unwrap()));
            }
        }
        let mut found = Vec::new();
        walk(&self.path().join(".hamn"), &mut found);
        found.sort();
        found
    }
}

fn idle() -> Value {
    json!({"state": "running", "openConnections": 0, "lastActivityMs": null, "readySinceMs": 1797900000001u64,
        "from": [], "connects": []})
}

/// The regression: the running service was listed as a Docker VM, with a
/// Docker socket that does not exist and a failed query of it.
fn a_running_service_is_no_docker_vm_in_vm_access() {
    let home = Home::new();
    home.docker_profile("work");
    let before = home.succeeds(&["vm", "access"]);
    let here = home.succeeds(&["vm", "access", "--workspace", "."]);
    let web = make_service(home.path(), "web", "");
    let _owner = Owner::start(&web, "running", idle());
    assert_eq!(home.succeeds(&["vm", "access"]), before);
    assert_eq!(home.succeeds(&["vm", "access", "--workspace", "."]), here);
    home.refused(&["vm", "access", "--profile", "web"], "invalidRequest", "web is a service, and a service VM has no Docker");
}

fn docker_profiles_look_the_same_beside_services() {
    let home = Home::new();
    home.docker_profile("work");
    let (list, status) = (home.succeeds(&["vm", "list"]), home.succeeds(&["vm", "status", "--profile", "work"]));
    assert!(services::launchctl_calls(home.path()).is_empty(), "launchd was asked without a service");
    make_service(home.path(), "web", "");
    let beside = home.succeeds(&["vm", "list"]);
    let docker: Vec<_> = beside.as_array().unwrap().iter().filter(|row| row.get("kind").is_none()).cloned().collect();
    // Other programs use the disk between the two reads.
    let but_free_space = |rows: &[Value]| -> Vec<Value> {
        rows.iter().cloned().map(|mut row| { row["hostFreeMiB"] = Value::Null; row }).collect()
    };
    assert_eq!(but_free_space(&docker), but_free_space(list.as_array().unwrap()));
    let mut again = home.succeeds(&["vm", "status", "--profile", "work"]);
    again["hostFreeMiB"] = status["hostFreeMiB"].clone();
    assert_eq!(again, status);
}

fn each_state_of_a_service_is_told() {
    let home = Home::new();
    make_service(home.path(), "db", "");
    let web = make_service(home.path(), "web",
        "listen: \"127.0.0.1:20001\"\nprotocol: http\nidleSeconds: 60\nconnects:\n  - \"db\"\n");
    let row = home.row("web");
    for (key, value) in [("kind", json!("Service")), ("state", json!("stopped")), ("address", json!("127.0.0.1:20001")),
        ("protocol", json!("http")), ("port", json!(8080)), ("memoryMiB", json!(256)), ("idleSeconds", json!(60)),
        ("atLogin", json!(false)), ("connects", json!(["db"])), ("openConnections", Value::Null), ("lastResult", Value::Null)] {
        assert_eq!(row[key], value, "{key}: {row}");
    }
    assert_eq!(row["image"]["reference"], "nginx:1.27", "{row}");
    assert!(row["wake"]["admitted"].is_boolean(), "{row}");
    home.register("web");
    assert_eq!(home.row("web")["state"], "asleep");
    {
        let _owner = Owner::start(&web, "starting", idle());
        assert_eq!(home.row("web")["state"], "starting");
    }
    let _owner = Owner::start(&web, "running", json!({"state": "running", "openConnections": 2,
        "lastActivityMs": 1797900000123u64, "readySinceMs": 1797900000001u64, "from": [{"name": "db", "open": 1}],
        "connects": [{"name": "db", "open": 1, "total": 5, "failed": 1, "lastActivityMs": null, "lastFailure": "refused"}]}));
    let row = home.row("web");
    assert!(row["state"] == "running" && row["openConnections"] == 2 && row["wake"].is_null(), "{row}");
    let status = home.succeeds(&["vm", "status", "--profile", "web"]);
    assert_eq!(status["targets"], json!([{"name": "db", "state": "stopped", "address": null, "openConnections": 1,
        "totalConnections": 5, "failedConnections": 1, "lastActivityMs": null, "lastFailure": "refused"}]), "{status}");
    assert_eq!(status["from"], json!([{"name": "db", "openConnections": 1}]), "{status}");
    assert_eq!(home.succeeds(&["vm", "status", "--profile", "db"])["usedBy"], json!(["web"]));
}

/// The path of every member in `value`, with `[]` for the entries of an array.
fn members(value: &Value, path: &str, found: &mut BTreeSet<String>) {
    match value {
        Value::Object(object) => {
            for (name, value) in object {
                let path = if path.is_empty() { name.clone() } else { format!("{path}.{name}") };
                members(value, &path, found);
                found.insert(path);
            }
        }
        Value::Array(entries) => entries.iter().for_each(|entry| members(entry, &format!("{path}[]"), found)),
        _ => {}
    }
}

/// The other half of the comparison is `view::tests::same_members_as_macos` in
/// control/service, which gives the same services to the code of Linux.
fn the_members_are_those_of_the_reference_file() {
    let home = Home::new();
    let db = make_service(home.path(), "db", "");
    let web = make_service(home.path(), "web", "listen: \"127.0.0.1:20001\"\nprotocol: http\nidleSeconds: 60\n\
        connects:\n  - \"db\"\ndata:\n  mountPoint: \"/data\"\n  sizeGiB: 1\n");
    let config = web.join("config.yaml");
    let old = fs::read_to_string(&config).unwrap();
    let now = old.replace("  reference: \"nginx:1.27\"\n", "  build:\n    context: \"/srv\"\n    dockerfile: \"/srv/D\"\n    \
        args:\n      \"MODE\": \"canary-of-a-build-argument\"\n");
    assert_ne!(old, now);
    private_file(&config, &now);
    let owner = System.identity(std::process::id() as i32).unwrap();
    private_file(&web.join("service-replacement.json"), &json!({"schemaVersion": 1, "previousConfig": old,
        "wasStopped": false, "pid": owner.pid, "startSec": owner.start_sec, "startUsec": owner.start_usec}).to_string());
    record_result(&web, &json!({"reason": "admission", "result": "refused", "refusal": {"admission": "refused"}}));
    record_result(&db, &json!({}));
    // A real one, which leaves its record.
    home.register("web");
    home.succeeds(&["vm", "stop", "--profile", "web", "--yes"]);
    let _owner = Owner::start(&web, "running", json!({"state": "running", "openConnections": 1,
        "lastActivityMs": 1797900000123u64, "readySinceMs": 1797900000001u64, "from": [{"name": "db", "open": 1}],
        "connects": [{"name": "db", "open": 1, "total": 5, "failed": 1, "lastActivityMs": 5, "lastFailure": "refused"}]}));
    let mut told = String::new();
    for (command, words) in [("vm list", &["vm", "list"][..]), ("vm status", &["vm", "status", "--profile"])] {
        let mut found = BTreeSet::new();
        for name in ["db", "web"] {
            let row = if command == "vm list" { home.row(name) } else { home.succeeds(&[words, &[name]].concat()) };
            members(&row, "", &mut found);
        }
        told += &format!("[{command}]\n");
        for path in found {
            told += &format!("{path}\n");
        }
    }
    let reference = include_str!("../../../../tests/host/service_view_members.txt");
    let reference: String = reference.lines().filter(|line| !line.starts_with('#')).map(|line| format!("{line}\n")).collect();
    assert_eq!(told, reference, "tests/host/service_view_members.txt is not what macOS says");
}

fn a_failed_service_says_what_was_wrong() {
    let home = Home::new();
    let web = make_service(home.path(), "web", "");
    record_result(&web, &json!({}));
    assert_eq!(home.row("web")["lastResult"]["message"], "waited for port 8080, but 3000 is open");
    record_result(&web, &json!({"reason": "exited", "listening": [], "detail": "x".repeat(511),
        "exit": {"code": 3, "signal": 0, "oom": false}}));
    let last = home.succeeds(&["vm", "status", "--profile", "web"])["lastResult"].clone();
    assert!(last["exitCode"] == 3 && last["detail"].as_str().unwrap().len() == 511, "{last}");
    // A record that nothing here wrote is not repeated to the terminal.
    private_file(&web.join("service-result.json"), "{\"schemaVersion\":1,\"detail\":\"\\u001b[31mred\"}");
    assert!(home.row("web")["lastResult"]["error"].is_string());
}

/// A service without cpus, and one whose file is no YAML any more.
fn make_unreadable(home: &Home) {
    for (name, cpus) in [("bad", ""), ("torn", "cpus: [\n")] {
        let config = make_service(home.path(), name, "").join("config.yaml");
        let text = fs::read_to_string(&config).unwrap();
        private_file(&config, &text.replace("cpus: 2\n", cpus));
        home.register(name);
    }
}

/// The regression: it was listed as a Docker VM that is stopped, for a reason
/// of the reader of Docker profiles, while a connection still woke it.
fn a_service_that_cannot_be_read_is_still_a_service() {
    let home = Home::new();
    home.docker_profile("work");
    let access = home.succeeds(&["vm", "access"]);
    make_unreadable(&home);
    let directory = home.path().canonicalize().unwrap().join(".hamn/bad");
    let mut row = home.row("bad");
    assert_eq!(Path::new(row["directory"].as_str().unwrap()).canonicalize().unwrap(), directory);
    row.as_object_mut().unwrap().remove("directory");
    assert_eq!(row, json!({"kind": "Service", "name": "bad", "state": "asleep", "configurationError": "cpus is required"}));
    home.refused(&["vm", "status", "--profile", "bad"], "profileUnavailable",
        "cannot read the configuration of profile bad: cpus is required");
    let torn = home.row("torn");
    assert!(torn["kind"] == "Service" && torn["state"] == "asleep", "{torn}");
    home.refused(&["vm", "status", "--profile", "torn"], "profileUnavailable", torn["configurationError"].as_str().unwrap());
    assert_eq!(home.succeeds(&["vm", "access"]), access);
    fs::remove_file(home.path().join("registered/bad")).unwrap();
    assert_eq!(home.row("bad")["state"], "stopped");
    // A Docker profile keeps its row.
    private_file(&home.path().join(".hamn/work/config.yaml"), "cpus: x\n");
    let docker = home.row("work");
    assert!(docker.get("kind").is_none() && docker["configurationError"].is_string(), "{docker}");
}

/// The regression: the service was stopped, but its status could not be read
/// afterwards, and that was reported as the result.
fn a_stop_that_worked_is_no_failure() {
    let home = Home::new();
    make_unreadable(&home);
    make_service(home.path(), "web", "");
    home.register("web");
    assert_eq!(home.succeeds(&["vm", "stop", "--profile", "bad", "--yes"]), json!({"name": "bad", "state": "stopped",
        "statusError": "cannot read the configuration of profile bad: cpus is required"}));
    let torn = home.succeeds(&["vm", "stop", "--profile", "torn", "--yes"]);
    assert!(torn["state"] == "stopped" && torn["statusError"].is_string(), "{torn}");
    assert!(!home.path().join("registered/bad").exists() && !home.path().join("registered/torn").exists());
    let web = home.succeeds(&["vm", "stop", "--profile", "web", "--yes"]);
    assert!(web["state"] == "stopped" && web["kind"] == "Service" && web.get("statusError").is_none(), "{web}");
    // What did not work still fails.
    home.refused(&["vm", "start", "--profile", "bad", "--yes"], "operationFailed", "cpus is required");
    home.refused(&["vm", "stop", "--profile", "nobody", "--yes"], "operationFailed", "does not exist");
}

/// Everything here is safe to repeat every few seconds, as the TUI does.
fn looking_neither_connects_nor_writes() {
    let home = Home::new();
    let address = TcpListener::bind("127.0.0.1:0").unwrap();
    address.set_nonblocking(true).unwrap();
    let web = make_service(home.path(), "web",
        &format!("listen: \"{}\"\nprotocol: tcp\n", address.local_addr().unwrap()));
    let mesh = UnixListener::bind(web.join("mesh.sock")).unwrap();
    mesh.set_nonblocking(true).unwrap();
    private_file(&web.join("logs/service.log"), "one\ntwo\n");
    let archives = home.path().join("archives");
    private_directory(&archives);
    let _owner = Owner::start(&web, "running", idle());
    let look = || {
        home.succeeds(&["vm", "list"]);
        home.succeeds(&["vm", "status", "--profile", "web"]);
        home.succeeds(&["vm", "access"]);
        home.succeeds(&["vm", "logs", "--profile", "web"]);
    };
    look();
    let before = home.listing();
    look();
    let archive = archives.join("web.tar");
    home.succeeds(&["vm", "diagnostics", "--profile", "web", "--yes", "--path", archive.to_str().unwrap()]);
    assert_eq!(home.listing(), before);
    assert_eq!(address.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(mesh.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

fn commands_that_need_docker_refuse_a_service() {
    let home = Home::new();
    let web = make_service(home.path(), "web", "");
    let _owner = Owner::start(&web, "running", idle());
    for arguments in [&["vm", "env"][..], &["docker", "containers", "list"], &["docker", "images", "list"],
        &["docker", "containers", "stop", "app", "--yes"]] {
        home.refused(&[arguments, &["--profile", "web"]].concat(), "invalidRequest",
            "profile web is a service, and a service VM has no Docker");
    }
}

fn logs_are_the_last_lines_that_a_service_printed() {
    let home = Home::new();
    home.docker_profile("work");
    let logs = make_service(home.path(), "web", "").join("logs");
    assert_eq!(home.succeeds(&["vm", "logs", "--profile", "web"]),
        json!({"profile": "web", "lines": [], "truncated": false}));
    private_file(&logs.join("service.previous.log"), "one\ntwo\n");
    fs::write(logs.join("service.log"), b"three \xff\x1b[31mred\nfour\n").unwrap();
    fs::set_permissions(logs.join("service.log"), std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    let all = home.succeeds(&["vm", "logs", "--profile", "web"]);
    assert_eq!(all["lines"], json!(["one", "two", "three \u{fffd}\u{1b}[31mred", "four"]), "{all}");
    assert_eq!(home.succeeds(&["vm", "logs", "--profile", "web", "--tail", "1"])["lines"], json!(["four"]));
    home.refused(&["vm", "logs", "--profile", "web", "--follow"], "invalidRequest", "--watch");
    home.refused(&["vm", "logs", "--profile", "web", "--tail", "0"], "invalidRequest", "1..10000");
    home.refused(&["vm", "logs"], "invalidRequest", "--profile is required");
    home.refused(&["vm", "logs", "--profile", "work"], "invalidRequest", "is a Docker VM");
    home.refused(&["vm", "logs", "--profile", "nobody"], "profileUnavailable", "does not exist");
}

fn the_schema_needs_no_profile_and_its_example_is_accepted() {
    let home = Home::new();
    let answer = home.succeeds(&["vm", "schema"]);
    assert!(!home.path().join(".hamn").exists(), "a read made ~/.hamn");
    assert_eq!(answer["schema"]["$schema"], "https://json-schema.org/draft/2020-12/schema");
    let folder = home.path().join("app");
    private_directory(&folder);
    let definition = folder.join("service.yaml");
    fs::write(&definition, answer["example"]["definition"].as_str().unwrap()).unwrap();
    fs::write(folder.join("Dockerfile"), answer["example"]["dockerfile"].as_str().unwrap()).unwrap();
    let name = answer["example"]["name"].as_str().unwrap();
    let plan = home.succeeds(&["vm", "apply", "--profile", name, "--file", definition.to_str().unwrap(), "--dry-run"]);
    assert!(plan["action"] == "create" && plan["dryRun"] == true && plan.get("warnings").is_none(), "{plan}");
    // vm apply itself gets as far as the Docker VM, which this HOME has not.
    home.refused(&["vm", "apply", "--profile", name, "--file", definition.to_str().unwrap(), "--yes"],
        "dockerUnavailable", "profile default does not exist");
    assert_eq!(plan["buildCheck"]["checked"], false, "{plan}");
    let build = &answer["schema"]["properties"]["spec"]["properties"]["image"]["properties"]["build"];
    assert!(build["description"].as_str().unwrap().contains("buildx"), "{build}");
}

/// Writes a definition with this image into a folder of its own, since a build
/// may not use HOME itself, and returns the file.
fn definition_file(home: &Home, name: &str, image: &str, root: u32) -> String {
    let folder = home.path().join("app");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("Dockerfile"), "FROM scratch\n").unwrap();
    let file = folder.join("service.yaml");
    fs::write(&file, format!("apiVersion: hamn/v1\nkind: Service\nmetadata: {{name: {name}}}\nspec:\n  \
        image: {{profile: default, {image}}}\n  port: 8080\n  cpus: 2\n  memoryMiB: 256\n  rootGiB: {root}\n")).unwrap();
    file.to_str().unwrap().to_owned()
}

/// `Home::run` looks for the value in all that the command prints.
fn a_dry_run_shows_only_the_names_of_build_arguments() {
    let home = Home::new();
    make_service(home.path(), "web", "");
    let build = format!("build: {{context: ., args: {{NPM_TOKEN: {}}}}}", CANARIES[3]);
    for (name, action, warnings) in [("fresh", "create", 0), ("web", "configure", 1)] {
        let file = definition_file(&home, name, &build, 4);
        let plan = home.succeeds(&["vm", "apply", "--profile", name, "--file", &file, "--dry-run"]);
        assert_eq!(plan["action"], action, "{plan}");
        assert_eq!(plan["definition"]["image"]["build"]["args"], json!(["NPM_TOKEN"]), "{plan}");
        assert_eq!(plan["warnings"].as_array().map_or(0, Vec::len), warnings, "{plan}");
        assert!(plan["buildCheck"]["reason"].as_str().unwrap().contains("profile default does not exist"), "{plan}");
        home.refused(&["vm", "apply", "--profile", name, "--file", &file, "--yes"], "dockerUnavailable", "profile default does not exist");
    }
}

fn a_dry_run_says_what_a_change_would_lose() {
    let home = Home::new();
    make_service(home.path(), "web", "");
    let plan = |image: &str, root: u32| {
        let file = definition_file(&home, "web", image, root);
        home.succeeds(&["vm", "apply", "--profile", "web", "--file", &file, "--dry-run"])
    };
    let (same, other) = ("reference: \"nginx:1.27\"", "reference: \"nginx:1.28\"");
    for (image, root, warning) in [(same, 8, "since rootGiB changes"), (other, 8, "since rootGiB changes"), (other, 4, "if this is another image, which is not known")] {
        let plan = plan(image, root);
        assert!(plan["action"] == "configure" && plan["warnings"].as_array().unwrap().len() == 1, "{plan}");
        let text = plan["warnings"][0].as_str().unwrap();
        assert!(text.contains(warning) && text.contains("every file written outside the data disk is lost"), "{plan}");
    }
    // The same tag can name a newer image, which only the Docker VM knows. That
    // the root disk stays for the same one is in the suite service-build.
    let unknown = plan(same, 4);
    assert!(unknown["rootDisk"] == "unknown" && unknown["image"]["checked"] == false, "{unknown}");
    assert!(unknown["warnings"][0].as_str().unwrap().contains("which is not known"), "{unknown}");
}
