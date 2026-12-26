//! `vm diagnostics` archives: private, atomic, never replacing existing files
//! or following symlinks, bounded, and free of credentials. Each case uses a
//! fresh HOME with one created (never started) profile whose logs and files
//! plant credential canaries.
use crate::runner::{self, case};
use crate::support::{hamn, tmp::TempDir};
use regex::bytes::Regex;
use sha2::{Digest, Sha256};
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

pub fn main(filters: &[String]) -> ExitCode {
    runner::run(
        "diagnostics",
        "diagnostic archives are bounded, atomic, and credential-redacted",
        vec![
            case("archive_is_private_complete_and_redacted", archive_is_private_complete_and_redacted),
            case("operation_error_is_redacted", operation_error_is_redacted),
            case("guest_filesystem_record_is_reported_and_redacted", guest_filesystem_record_is_reported_and_redacted),
            #[cfg(target_os = "macos")]
            case("a_service_archive_leaves_out_what_the_service_printed", a_service_archive_leaves_out_what_the_service_printed),
            #[cfg(target_os = "macos")]
            case("a_service_that_cannot_be_read_still_has_an_archive", a_service_that_cannot_be_read_still_has_an_archive),
            case("existing_files_and_symlinks_are_never_replaced", existing_files_and_symlinks_are_never_replaced),
            case("bounded_tail_drops_its_partial_first_line", bounded_tail_drops_its_partial_first_line),
            case("log_symlinks_are_not_followed", log_symlinks_are_not_followed),
            case("default_archive_is_private_below_hamn", default_archive_is_private_below_hamn),
            case("missing_path_value_is_an_invalid_request", missing_path_value_is_an_invalid_request),
            case("leak_detector_reports_each_credential_kind", leak_detector_reports_each_credential_kind),
        ],
        filters,
    )
}

const TOKEN: &str = "hamn-diagnostic-token-canary-9f31e7";
const KEY: &str = "HamnPrivateKeyPayloadCanary9f31e7";
const SECRET: &str = "hamn-arbitrary-secret-data-canary-9f31e7";
const KUBECONFIG: &str = "hamn-kubeconfig-file-canary-9f31e7";
const BOUNDARY: &str = "hamn-tail-boundary-canary-value";
const SYMLINK: &str = "hamn-symlink-log-canary-value";
const MULTILINE: &str = "hamn-multiline-credential-canary-value";
const DIRECTORY_SYMLINK: &str = "hamn-log-directory-symlink-canary-value";
const ANSI: &str = "hamn-ansi-obfuscated-token-canary-value";
const JSON_DATA: &str = "hamn-json-data-before-kind-canary-value";
const PRIVATE_BLOCK: &str = "HamnIndependentPrivateBlockCanary9f31e7";
const OPAQUE_HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OPAQUE_BASE64URL: &str = "abcdefghijklmnopqrstuvwxyz0123456789_-abcdefghijklmnop";
const OPAQUE_SHORT: &str = "ghijklmnopqrstuvwxyz0123456789abcdefgh";
const BOOTSTRAP_TOKEN: &str = "abcdef.0123456789abcdef";
// Assembled so that no private-key block appears literally in tracked source.
const BEGIN_KEY: &str = concat!("-----BEGIN ", "PRIVATE KEY-----");
const END_KEY: &str = concat!("-----END ", "PRIVATE KEY-----");
const CANARIES: &[&str] = &[
    TOKEN,
    KEY,
    SECRET,
    KUBECONFIG,
    BOUNDARY,
    SYMLINK,
    MULTILINE,
    DIRECTORY_SYMLINK,
    ANSI,
    JSON_DATA,
    PRIVATE_BLOCK,
    OPAQUE_HEX,
    OPAQUE_BASE64URL,
    OPAQUE_SHORT,
    BOOTSTRAP_TOKEN,
];

/// A HOME with a created `default` profile, a kubeconfig and a private key
/// file holding canaries, and canary-bearing serial and vmrun logs.
struct Home {
    directory: TempDir,
}

impl Home {
    fn new() -> Self {
        let home = Self { directory: TempDir::new("hamn-diagnostics-") };
        let created = home.hamn(&["vm", "create", "--profile", "default", "--yes"]);
        assert!(created.status.success(), "{created:?}");
        fs::create_dir_all(home.logs()).unwrap();
        fs::create_dir_all(home.path().join(".kube")).unwrap();
        private_file(
            &home.path().join(".kube/config"),
            &format!(
                "apiVersion: v1\nkind: Config\nclusters: []\nusers:\n- name: diagnostic-test\n  user:\n    token: {KUBECONFIG}\ncurrent-context: diagnostic-test\n"
            ),
        );
        private_file(
            &home.profile().join("private-key.pem"),
            &format!("{BEGIN_KEY}\n{KEY}\n{END_KEY}\n"),
        );
        private_file(
            &home.logs().join("serial.log"),
            &format!(
                "serial console initialized safely\nserial console resumed safely\n{OPAQUE_HEX}\n{OPAQUE_BASE64URL}\n{OPAQUE_SHORT}\n\
                 bootstrap handshake {BOOTSTRAP_TOKEN} accepted\n\
                 bootstrap handshake abcde.1123456789abcdef preserved\n\
                 bootstrap handshake ghijkl.0123456789abcde preserved\n\
                 bootstrap handshake abcdefg.1123456789abcdef preserved\n\
                 bootstrap handshake ghijkl.0123456789abcdef0 preserved\n\
                 token: {TOKEN}\n{BEGIN_KEY}\n{KEY}\n{END_KEY}\n\
                 password:\n  {MULTILINE}\nserial console resumed after redaction safely\n"
            ),
        );
        private_file(
            &home.logs().join("vmrun.log"),
            &format!(
                "vmrun started safely\nto\x1b[31mken: {ANSI}\nAuthorization: Bearer {TOKEN}\nenv:\n  - name: arbitrary\n    value: {SECRET}\n\
                 kind: Secret\ndata:\n  arbitrary-name: {SECRET}\nvmrun completed after redaction safely\n"
            ),
        );
        private_file(
            &home.logs().join("serial.previous.log"),
            &format!("previous boot console kept safely\ntoken: {TOKEN}\n"),
        );
        private_file(
            &home.logs().join("port-observer.log"),
            &format!("port observer started safely\ntoken: {TOKEN}\nhamn: cannot bind host tcp port 127.0.0.1:5432\n"),
        );
        // A start rejected before any VM work leaves a failed operation record.
        let rejected = home.hamn(&["vm", "start", "--profile", "default", "--disk", "1", "--yes"]);
        assert!(!rejected.status.success() && home.profile().join("operation.json").is_file(), "{rejected:?}");
        home
    }

    fn path(&self) -> &Path {
        self.directory.path()
    }

    fn profile(&self) -> PathBuf {
        self.path().join(".hamn/default")
    }

    fn logs(&self) -> PathBuf {
        self.profile().join("logs")
    }

    fn hamn(&self, arguments: &[&str]) -> Output {
        Command::new(hamn()).env("HOME", self.path()).arg("--headless").args(arguments).output().expect("run hamn")
    }

    fn diagnostics(&self, path: &Path) -> Output {
        let path = path.to_str().unwrap();
        self.hamn(&["vm", "diagnostics", "--profile", "default", "--yes", "--path", path])
    }

    /// Creates an archive at `name`, extracts it beside itself and checks
    /// that the extracted bundle leaks no credential or canary.
    fn extracted(&self, name: &str) -> PathBuf {
        let archive = self.path().join(format!("{name}.tar"));
        let result = self.diagnostics(&archive);
        assert!(result.status.success(), "{result:?}");
        let directory = self.path().join(name);
        fs::create_dir(&directory).unwrap();
        run(Command::new("/usr/bin/tar").arg("-xf").arg(&archive).arg("-C").arg(&directory));
        assert_redacted(&directory);
        directory
    }
}

fn private_file(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

fn run(command: &mut Command) -> String {
    let output = command.output().unwrap_or_else(|error| panic!("{command:?}: {error}"));
    assert!(output.status.success(), "{command:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

fn lines(path: &Path) -> Vec<String> {
    fs::read_to_string(path).unwrap().lines().map(str::to_owned).collect()
}

fn has_line(path: &Path, line: &str) -> bool {
    lines(path).iter().any(|actual| actual == line)
}

fn archive_is_private_complete_and_redacted() {
    let home = Home::new();
    let archive = home.path().join("output with spaces/nested/diagnostic archive.tar");
    let result = home.diagnostics(&archive);
    assert!(result.status.success(), "{result:?}");
    assert!(result.stderr.is_empty(), "{}", String::from_utf8_lossy(&result.stderr));
    let text = String::from_utf8(result.stdout).unwrap();
    for field in [r#""schemaVersion":1"#, r#""operation":"diagnostics.create""#, r#""format":"ustar""#, r#""redacted":true"#] {
        assert!(text.contains(field), "{field}: {text}");
    }
    assert!(text.contains(archive.to_str().unwrap()), "{text}");
    assert!(archive.is_file());
    assert_eq!(mode(&archive), 0o600);
    assert_eq!(mode(archive.parent().unwrap()), 0o700);
    let temporary = fs::read_dir(archive.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.contains(".tmp."))
        .collect::<Vec<_>>();
    assert!(temporary.is_empty(), "diagnostic creation left a temporary archive: {temporary:?}");

    let mut members: Vec<String> =
        run(Command::new("/usr/bin/tar").arg("-tf").arg(&archive)).lines().map(str::to_owned).collect();
    members.sort();
    assert_eq!(
        members,
        [
            "logs/port-observer.log",
            "logs/serial.log",
            "logs/serial.previous.log",
            "logs/vmrun.log",
            "manifest.json",
            "operation.json",
            "status.json"
        ]
    );

    let extracted = home.path().join("extracted");
    fs::create_dir(&extracted).unwrap();
    run(Command::new("/usr/bin/tar").arg("-xf").arg(&archive).arg("-C").arg(&extracted));
    assert_redacted(&extracted);
    let serial = extracted.join("logs/serial.log");
    let vmrun = extracted.join("logs/vmrun.log");
    for line in [
        "serial console initialized safely",
        "serial console resumed safely",
        "serial console resumed after redaction safely",
        "bootstrap handshake abcde.1123456789abcdef preserved",
        "bootstrap handshake ghijkl.0123456789abcde preserved",
        "bootstrap handshake abcdefg.1123456789abcdef preserved",
        "bootstrap handshake ghijkl.0123456789abcdef0 preserved",
        "[REDACTED sensitive log line]",
    ] {
        assert!(has_line(&serial, line), "serial.log lacks {line:?}: {:?}", lines(&serial));
    }
    for line in ["vmrun started safely", "vmrun completed after redaction safely"] {
        assert!(has_line(&vmrun, line), "vmrun.log lacks {line:?}: {:?}", lines(&vmrun));
    }
    let previous = extracted.join("logs/serial.previous.log");
    for line in ["previous boot console kept safely", "[REDACTED sensitive log line]"] {
        assert!(has_line(&previous, line), "serial.previous.log lacks {line:?}: {:?}", lines(&previous));
    }
    let observer = extracted.join("logs/port-observer.log");
    for line in ["port observer started safely", "[REDACTED sensitive log line]", "hamn: cannot bind host tcp port 127.0.0.1:5432"] {
        assert!(has_line(&observer, line), "port-observer.log lacks {line:?}: {:?}", lines(&observer));
    }
    // The status is the one `vm status` reports. Hamn creates no Docker
    // context, so none is named.
    let status: serde_json::Value = serde_json::from_str(&fs::read_to_string(extracted.join("status.json")).unwrap()).unwrap();
    assert!(status["schemaVersion"] == 1 && status["profile"] == "default", "{status}");
    assert!(status["vm"]["state"] == "stopped" && status["vm"]["dockerStatus"] == "unavailable", "{status}");
    assert!(status["hostFreeMiB"].as_u64().is_some_and(|free| free > 0), "{status}");
    assert_eq!(status["portForwardFailures"], serde_json::json!([]), "{status}");
    assert!(status["vm"].get("dockerContext").is_none(), "{status}");
    // No start found the guest disk damaged.
    assert_eq!(status["vm"]["guestFilesystem"], serde_json::Value::Null, "{status}");
    let live: serde_json::Value =
        serde_json::from_slice(&home.hamn(&["vm", "status", "--profile", "default"]).stdout).unwrap();
    let operation: serde_json::Value = serde_json::from_str(&fs::read_to_string(extracted.join("operation.json")).unwrap()).unwrap();
    assert_eq!(operation, live["data"]["lastOperation"]);
    assert!(operation["operation"] == "vm start" && operation["status"] == "failed", "{operation}");
    assert!(operation["error"].as_str().is_some_and(|error| error.contains("disk size cannot shrink")), "{operation}");
    let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(extracted.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["collectionPolicy"], "allowlisted metadata and bounded log tails");
    assert_eq!(
        manifest["files"],
        serde_json::json!([
            "status.json",
            "operation.json",
            "logs/serial.log",
            "logs/serial.previous.log",
            "logs/vmrun.log",
            "logs/port-observer.log"
        ])
    );
}

/// The operation record's error text is redacted like a log line, and the
/// rest of the record is kept.
fn operation_error_is_redacted() {
    let home = Home::new();
    let record = home.profile().join("operation.json");
    let mut value: serde_json::Value = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
    value["error"] = serde_json::json!(format!("token: {TOKEN}"));
    fs::write(&record, serde_json::to_string(&value).unwrap()).unwrap();
    let extracted = home.extracted("operation");
    let operation: serde_json::Value = serde_json::from_str(&fs::read_to_string(extracted.join("operation.json")).unwrap()).unwrap();
    assert_eq!(operation["error"], "[REDACTED sensitive log line]", "{operation}");
    assert!(operation["operation"] == "vm start" && operation["status"] == "failed", "{operation}");
}

/// A damaged guest disk that a start recorded is in the status, with the
/// guest's evidence redacted like a log line.
fn guest_filesystem_record_is_reported_and_redacted() {
    use std::os::unix::fs::MetadataExt;
    let home = Home::new();
    let disk = home.profile().join("disk.img");
    private_file(&disk, "disk\n");
    let metadata = fs::metadata(&disk).unwrap();
    let record = |detail: &str| {
        private_file(
            &home.profile().join("guest-filesystem.json"),
            &serde_json::json!({"schemaVersion": 1, "state": "unreadable", "detail": detail,
                "observedAt": 1790000000, "disk": format!("{}:{}", metadata.dev(), metadata.ino())})
            .to_string(),
        );
    };
    let evidence = "the guest cannot read its disk: /bin/bash: Input/output error";
    record(evidence);
    let status = |name: &str| -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(home.extracted(name).join("status.json")).unwrap()).unwrap()
    };
    let reported = status("guest-filesystem");
    assert_eq!(
        reported["vm"]["guestFilesystem"],
        serde_json::json!({"state": "unreadable", "detail": evidence, "observedAt": 1790000000}),
        "{reported}"
    );
    record(&format!("the guest cannot read its disk: token: {TOKEN}"));
    let redacted = status("guest-filesystem-redacted");
    assert_eq!(redacted["vm"]["guestFilesystem"]["detail"], "[REDACTED sensitive log line]", "{redacted}");
    assert_eq!(redacted["vm"]["guestFilesystem"]["state"], "unreadable", "{redacted}");
}

/// The archive of a service has its status, its last result and Hamn's own
/// logs, and nothing that holds a secret, a setting's value or its output.
#[cfg(target_os = "macos")]
fn a_service_archive_leaves_out_what_the_service_printed() {
    use crate::support::services::{self, CANARIES};
    const PRINTED: &str = "canary-that-the-service-printed";
    let directory = TempDir::new("hamn-diagnostics-");
    let home = directory.path();
    services::install_launchctl(home);
    let web = services::make_service(home, "web", "");
    services::record_result(&web, &serde_json::json!({"reason": "exited", "listening": [],
        "detail": format!("token: {TOKEN}"), "exit": {"code": 3, "signal": 0, "oom": false}}));
    private_file(&web.join("service-replacement.json"), &format!("{{\"old\":\"{}\"}}", CANARIES[1]));
    private_file(&web.join("logs/service.log"), &format!("{PRINTED}\n"));
    private_file(&web.join("logs/service.previous.log"), &format!("{PRINTED}\n"));
    private_file(&web.join("logs/serial.log"), &format!("guest booted safely\ntoken: {TOKEN}\n"));
    private_file(&web.join("logs/service-run.log"), "service process started safely\n");
    let hamn = |arguments: &[&str]| {
        Command::new(hamn()).env("HOME", home).env("PATH", format!("{}/bin:/usr/bin:/bin", home.display()))
            .arg("--headless").args(arguments).output().expect("run hamn")
    };
    let archive = home.join("web.tar");
    let result = hamn(&["vm", "diagnostics", "--profile", "web", "--yes", "--path", archive.to_str().unwrap()]);
    assert!(result.status.success(), "{result:?}");
    assert_eq!(mode(&archive), 0o600);
    let extracted = home.join("extracted");
    fs::create_dir(&extracted).unwrap();
    run(Command::new("/usr/bin/tar").arg("-xf").arg(&archive).arg("-C").arg(&extracted));
    assert_redacted(&extracted);
    let mut members: Vec<String> =
        run(Command::new("/usr/bin/tar").arg("-tf").arg(&archive)).lines().map(str::to_owned).collect();
    members.sort();
    assert_eq!(members, ["logs/serial.log", "logs/service-run.log", "manifest.json", "operation.json", "status.json"]);
    let bytes = fs::read(&archive).unwrap();
    for canary in CANARIES.iter().chain([&PRINTED]) {
        assert!(!bytes.windows(canary.len()).any(|window| window == canary.as_bytes()), "{canary}");
    }
    assert!(has_line(&extracted.join("logs/serial.log"), "guest booted safely"));
    assert!(has_line(&extracted.join("logs/service-run.log"), "service process started safely"));
    let status: serde_json::Value = serde_json::from_str(&fs::read_to_string(extracted.join("status.json")).unwrap()).unwrap();
    assert!(status["profile"] == "web" && status["service"]["state"] == "stopped", "{status}");
    let last = &status["service"]["lastResult"];
    assert!(last["exitCode"] == 3 && last["reason"] == "exited" && last["detail"] == "[REDACTED sensitive log line]", "{status}");
    let manifest: serde_json::Value = serde_json::from_str(&fs::read_to_string(extracted.join("manifest.json")).unwrap()).unwrap();
    assert_eq!(manifest["files"],
        serde_json::json!(["status.json", "operation.json", "logs/serial.log", "logs/service-run.log"]));
}

/// A definition that cannot be read is when a bug report is needed.
#[cfg(target_os = "macos")]
fn a_service_that_cannot_be_read_still_has_an_archive() {
    use crate::support::services::{self, CANARIES};
    let directory = TempDir::new("hamn-diagnostics-");
    let home = directory.path();
    services::install_launchctl(home);
    // Without cpus, no YAML any more, and without its kind.
    for (name, lost, left) in [("bad", "cpus: 2\n", ""), ("torn", "cpus: 2\n", "cpus: [\n"), ("kindless", "kind: Service\n", "")] {
        let service = services::make_service(home, name, "");
        let config = fs::read_to_string(service.join("config.yaml")).unwrap();
        assert!(config.contains(lost));
        private_file(&service.join("config.yaml"), &config.replace(lost, left));
        private_file(&service.join("root-a.img"), "");
        private_file(&service.join("logs/service-run.log"), "service process started safely\n");
        let archive = home.join(format!("{name}.tar"));
        let result = Command::new(hamn()).env("HOME", home).env("PATH", format!("{}/bin:/usr/bin:/bin", home.display()))
            .args(["--headless", "vm", "diagnostics", "--profile", name, "--yes", "--path"]).arg(&archive).output().expect("run hamn");
        assert!(result.status.success(), "{result:?}");
        let member = |name: &str| run(Command::new("/usr/bin/tar").arg("-xOf").arg(&archive).arg(name));
        let status: serde_json::Value = serde_json::from_str(&member("status.json")).unwrap();
        let mut service = status["service"].clone();
        let reason = service.as_object_mut().unwrap().remove("configurationError").unwrap();
        let prefix = format!("cannot read the configuration of profile {name}: ");
        assert!(reason.as_str().unwrap().strip_prefix(&prefix).is_some_and(|rest| !rest.is_empty()), "{reason}");
        assert!(name != "bad" || reason.as_str().unwrap().ends_with(": cpus is required"), "{reason}");
        assert_eq!(service, serde_json::json!({"kind": "Service", "name": name, "state": "stopped"}));
        assert_eq!(member("operation.json").trim(), "null");
        assert!(member("logs/service-run.log").contains("service process started safely"));
        let bytes = fs::read(&archive).unwrap();
        for canary in CANARIES {
            assert!(!bytes.windows(canary.len()).any(|window| window == canary.as_bytes()), "{canary}");
        }
    }
}

fn existing_files_and_symlinks_are_never_replaced() {
    let home = Home::new();
    let archive = home.path().join("archive.tar");
    assert!(home.diagnostics(&archive).status.success());
    let digest = Sha256::digest(fs::read(&archive).unwrap());
    let existing = home.diagnostics(&archive);
    assert!(!existing.status.success(), "diagnostics replaced an existing archive");
    assert!(String::from_utf8_lossy(&existing.stdout).contains("cannot create diagnostic archive"), "{existing:?}");
    assert_eq!(Sha256::digest(fs::read(&archive).unwrap()), digest);

    let outside = home.path().join("outside");
    fs::write(&outside, "outside-unchanged\n").unwrap();
    let link = home.path().join("output-link.tar");
    symlink(&outside, &link).unwrap();
    assert!(!home.diagnostics(&link).status.success(), "diagnostics replaced an output symlink");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside-unchanged\n");
}

/// A field name before the tail's read window must not leave its value
/// behind: the partial first line of a bounded tail is dropped. A JSON
/// Secret's data before its `kind` is also redacted.
fn bounded_tail_drops_its_partial_first_line() {
    let home = Home::new();
    let mut serial = b"token: ".to_vec();
    serial.extend(std::iter::repeat_n(b'x', 140 * 1024));
    serial.extend(format!("{BOUNDARY}\ntail boundary completed safely\n").as_bytes());
    fs::write(home.logs().join("serial.log"), serial).unwrap();
    fs::write(
        home.logs().join("vmrun.log"),
        format!(
            "vmrun JSON diagnostic line safely\n{{\n  \"data\" : {{\n    \"opaque\": \"{JSON_DATA}\"\n  }},\n  \"kind\": \"Secret\"\n}}\n"
        ),
    )
    .unwrap();
    let extracted = home.extracted("boundary");
    assert!(has_line(&extracted.join("logs/serial.log"), "tail boundary completed safely"));
}

fn log_symlinks_are_not_followed() {
    let home = Home::new();
    let outside = home.path().join("outside-secret-log");
    fs::write(&outside, format!("{SYMLINK}\n")).unwrap();
    fs::remove_file(home.logs().join("serial.log")).unwrap();
    symlink(&outside, home.logs().join("serial.log")).unwrap();
    fs::write(
        home.logs().join("vmrun.log"),
        format!(
            "vmrun private block diagnostic line safely\n{BEGIN_KEY}\n{PRIVATE_BLOCK}\n{END_KEY}\nvmrun after private block safely\n"
        ),
    )
    .unwrap();
    let extracted = home.extracted("symlink-log");
    assert!(has_line(&extracted.join("logs/serial.log"), "(log unavailable)"));
    assert!(has_line(&extracted.join("logs/vmrun.log"), "vmrun after private block safely"));

    // An intermediate logs-directory symlink is also rejected.
    fs::remove_dir_all(home.logs()).unwrap();
    let outside_logs = home.path().join("outside-logs");
    fs::create_dir(&outside_logs).unwrap();
    for name in ["serial.log", "vmrun.log"] {
        fs::write(outside_logs.join(name), format!("{DIRECTORY_SYMLINK}\n")).unwrap();
    }
    symlink(&outside_logs, home.logs()).unwrap();
    let extracted = home.extracted("symlink-log-directory");
    for name in ["serial.log", "vmrun.log"] {
        assert!(has_line(&extracted.join("logs").join(name), "(log unavailable)"), "{name}");
    }
}

fn default_archive_is_private_below_hamn() {
    let home = TempDir::new("hamn-diagnostics-default-");
    let hamn = |arguments: &[&str]| {
        Command::new(hamn()).env("HOME", home.path()).arg("--headless").args(arguments).output().expect("run hamn")
    };
    assert!(hamn(&["vm", "create", "--profile", "default", "--yes"]).status.success());
    let result = hamn(&["vm", "diagnostics", "--profile", "default", "--yes"]);
    assert!(result.status.success(), "{result:?}");
    let value: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    let path = PathBuf::from(value["data"]["path"].as_str().unwrap_or_else(|| panic!("no archive path: {value}")));
    assert!(
        path.starts_with(home.path().join(".hamn/diagnostics")) && path.extension().is_some_and(|extension| extension == "tar"),
        "default diagnostic path escaped ~/.hamn/diagnostics: {}",
        path.display()
    );
    assert!(path.is_file());
    assert_eq!(mode(&path), 0o600);
}

fn missing_path_value_is_an_invalid_request() {
    let home = Home::new();
    let result = home.hamn(&["vm", "diagnostics", "--profile", "default", "--yes", "--path"]);
    assert!(!result.status.success(), "diagnostics accepted a missing --path value");
    assert!(String::from_utf8_lossy(&result.stdout).contains(r#""code":"invalidRequest""#), "{result:?}");
}

/// Credential shapes that must not appear in any line of a diagnostic file,
/// as extended regular expressions matched line by line (like grep -E).
fn leak_patterns() -> Vec<(&'static str, Regex)> {
    let pattern = |category, expression: &str| (category, Regex::new(&format!("(?-u){expression}")).unwrap());
    vec![
        pattern("a private key", r"-----BEGIN ([A-Z0-9]+ )?PRIVATE KEY-----"),
        pattern(
            "a bearer credential",
            r"(^|[^[:alnum:]_])(Authorization:[[:space:]]*Bearer|Bearer)[[:space:]]+[A-Za-z0-9._~+/-]{8,}",
        ),
        pattern(
            "a credential field",
            r#"(^|[^[:alnum:]_])(token|access[_-]?token|refresh[_-]?token|password|client[-_]?key(-data)?|clientKeyData)[[:space:]"]*[:=][[:space:]]*"?[A-Za-z0-9+/_.=-]{4,}"#,
        ),
        pattern("an AWS access key", r"(^|[^A-Z0-9])(AKIA|ASIA)[A-Z0-9]{16}([^A-Z0-9]|$)"),
        pattern(
            "a JWT-like token",
            r"(^|[^A-Za-z0-9_-])[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}([^A-Za-z0-9_-]|$)",
        ),
        pattern("an opaque hexadecimal credential", r"^[[:space:]]*[[:xdigit:]]{32,}[[:space:]]*$"),
        pattern("an opaque encoded credential", r"^[[:space:]]*[A-Za-z0-9_+/-]{32,}={0,2}[[:space:]]*$"),
    ]
}

/// The leaks found in one file's contents: credential shapes, an embedded
/// kubeconfig (kind: Config with clusters: and users:), and canaries.
fn leaks(contents: &[u8]) -> Vec<&'static str> {
    let file_lines: Vec<&[u8]> = contents.split(|byte| *byte == b'\n').collect();
    let any = |regex: &Regex| file_lines.iter().any(|line| regex.is_match(line));
    let mut found: Vec<&'static str> =
        leak_patterns().into_iter().filter(|(_, regex)| any(regex)).map(|(category, _)| category).collect();
    let kubeconfig = [r"^[[:space:]]*kind:[[:space:]]*Config[[:space:]]*$", r"^[[:space:]]*clusters:[[:space:]]*$", r"^[[:space:]]*users:[[:space:]]*$"];
    if kubeconfig.iter().all(|expression| any(&Regex::new(&format!("(?-u){expression}")).unwrap())) {
        found.push("an embedded kubeconfig");
    }
    if CANARIES.iter().any(|canary| contents.windows(canary.len()).any(|window| window == canary.as_bytes())) {
        found.push("a secret canary");
    }
    found
}

/// An extracted bundle has at least one file, no symlinks, and no leaks.
fn assert_redacted(root: &Path) {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            assert!(!kind.is_symlink(), "diagnostic bundle contains a symlink: {}", path.display());
            if kind.is_dir() {
                pending.push(path);
            } else {
                files.push(path);
            }
        }
    }
    assert!(!files.is_empty(), "diagnostic bundle is empty");
    files.sort();
    let reported: Vec<String> = files
        .iter()
        .flat_map(|file| {
            let relative = file.strip_prefix(root).unwrap().display().to_string();
            leaks(&fs::read(file).unwrap()).into_iter().map(move |category| format!("{category} in {relative}"))
        })
        .collect();
    assert!(reported.is_empty(), "diagnostic bundle contains {}", reported.join(", "));
}

/// The detector itself: each credential shape is reported, a multi-line
/// value is not joined across lines, and ordinary log lines are clean.
fn leak_detector_reports_each_credential_kind() {
    let cases: &[(&str, &str)] = &[
        (concat!("-----BEGIN RSA ", "PRIVATE KEY-----\n"), "a private key"),
        ("Authorization: Bearer abcdefgh\n", "a bearer credential"),
        ("refresh_token=\"abcd\"\n", "a credential field"),
        (concat!("key AKIA", "ABCDEFGHIJKLMNOP used\n"), "an AWS access key"),
        ("jwt aaaaaaaaaaaaaaaa.bbbbbbbbbbbbbbbb.cccccccccccccccc\n", "a JWT-like token"),
        ("  0123456789abcdef0123456789ABCDEF  \n", "an opaque hexadecimal credential"),
        ("abcdefghijklmnopqrstuvwxyz0123456789+/==\n", "an opaque encoded credential"),
        ("kind: Config\nclusters:\nusers:\n", "an embedded kubeconfig"),
        (TOKEN, "a secret canary"),
    ];
    for (contents, category) in cases {
        assert!(leaks(contents.as_bytes()).contains(category), "{category} not reported for {contents:?}");
    }
    for clean in [
        "serial console initialized safely\n",
        "token:\n  x\n",
        "bootstrap handshake abcde.1123456789abcdef preserved\n",
        "kind: Config\nclusters:\n",
        "[REDACTED sensitive log line]\n",
    ] {
        assert!(leaks(clean.as_bytes()).is_empty(), "{clean:?}: {:?}", leaks(clean.as_bytes()));
    }
}
