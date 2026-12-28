//! Services (kind Service) of a disposable HOME, as far as the commands that
//! look at them can see: the files that a vm apply and a wake leave, a
//! launchctl that knows chosen names, and an owner of the VM, which is a
//! thread of the test process. No VM and no launchd job is made.
use crate::suites::workspace_live::processes::{System, Table};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, UNIX_EPOCH};

/// Values that a stored service holds and that no command may show.
pub const CANARIES: [&str; 4] =
    ["canary-of-an-environment-value", "canary-of-a-stored-secret", "canary-of-an-argument", "canary-of-a-build-argument"];
const IMAGE_ID: &str = "sha256:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff";

pub fn private_directory(path: &Path) {
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path).unwrap();
}

pub fn private_file(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

/// Installs `<home>/bin/launchctl`, which knows the services whose name is a
/// file in `<home>/registered`, forgets one at `bootout` and logs every call.
/// The caller puts `<home>/bin` on PATH.
pub fn install_launchctl(home: &Path) {
    private_directory(&home.join("bin"));
    private_directory(&home.join("registered"));
    let launchctl = home.join("bin/launchctl");
    let home = home.display();
    private_file(
        &launchctl,
        &format!(
            "#!/bin/sh\necho \"$*\" >> '{home}/launchctl-calls'\n\
             [ \"$1\" = bootout ] && exec /bin/rm \"{home}/registered/${{2##*.}}\"\n[ \"$1\" = print ] || exit 1\n\
             [ -e \"{home}/registered/${{2##*.}}\" ] && exit 0\nexit 113\n"
        ),
    );
    fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o700)).unwrap();
}

pub fn launchctl_calls(home: &Path) -> Vec<String> {
    fs::read_to_string(home.join("launchctl-calls")).unwrap_or_default().lines().map(str::to_owned).collect()
}

/// Stores the service `name` as vm apply would, with every kind of value that
/// has to stay secret, and returns its directory. `settings` are more lines of
/// config.yaml.
pub fn make_service(home: &Path, name: &str, settings: &str) -> PathBuf {
    let directory = home.join(".hamn").join(name);
    private_directory(&directory.join("logs"));
    let [environment, secret, argument, _] = CANARIES;
    private_file(
        &directory.join("config.yaml"),
        &format!(
            "kind: Service\nimage:\n  profile: default\n  reference: \"nginx:1.27\"\nport: 8080\ncpus: 2\n\
             memoryMiB: 256\nrootGiB: 4\nargs:\n  - \"{argument}\"\nenv:\n  \"MODE\": \"{environment}\"\n\
             secretEnv:\n  - \"API_KEY\"\n{settings}stored:\n  imageId: \"{IMAGE_ID}\"\n  \
             rootDisk: \"root-a.img\"\n  secrets:\n    \"API_KEY\": \"{secret}\"\n"
        ),
    );
    directory
}

const RESULT_MS: u64 = 1797900000000;

/// Records how the last wake of the service in `directory` ended. `changes`
/// replaces members of a failure that saw port 3000 open. The definition that
/// is there gets the age to be the one of that wake.
pub fn record_result(directory: &Path, changes: &Value) {
    let mut record = json!({"schemaVersion": 1, "result": "failed", "reason": "notReady",
        "timeMs": RESULT_MS, "pid": 1, "startSec": 1, "startUsec": 1, "request": "", "detail": "",
        "listening": [3000], "failures": 1, "lastFailureMs": RESULT_MS});
    for (key, value) in changes.as_object().unwrap() {
        record[key] = value.clone();
    }
    private_file(&directory.join("service-result.json"), &record.to_string());
    let config = fs::File::open(directory.join("config.yaml")).unwrap();
    config.set_modified(UNIX_EPOCH + Duration::from_millis(RESULT_MS)).unwrap();
}

/// The process that owns the VM of a profile, played by this test process.
/// Ends, and leaves no trace of itself, when dropped.
pub struct Owner {
    directory: PathBuf,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Owner {
    /// Serves the control socket of the profile in `directory`: `state` for
    /// `status`, and `answer` for `service`.
    pub fn start(directory: &Path, state: &str, answer: Value) -> Self {
        let id = System.identity(std::process::id() as i32).unwrap();
        private_file(&directory.join("vmrun.pid"), &format!("{}\n", id.pid));
        private_file(
            &directory.join("vmrun.identity"),
            &format!("{} {} {} {}\n", id.pid, id.start_sec, id.start_usec, id.executable_uuid),
        );
        let status = json!({"state": state, "pid": id.pid, "start_sec": id.start_sec, "start_usec": id.start_usec});
        let listener = UnixListener::bind(directory.join("vmrun.sock")).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stopping.load(Ordering::SeqCst) {
                    return;
                }
                let mut stream = stream.unwrap();
                let mut line = String::new();
                let _ = BufReader::new(&stream).read_line(&mut line);
                let reply = match serde_json::from_str::<Value>(&line).unwrap_or_default()["cmd"].as_str() {
                    Some("status") => &status,
                    Some("service") => &answer,
                    // Anything else would change the VM: no answer.
                    _ => continue,
                };
                // Like vmrun, the complete line in one write.
                let _ = stream.write_all(format!("{reply}\n").as_bytes());
            }
        });
        Self { directory: directory.to_owned(), stop, thread: Some(thread) }
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let socket = self.directory.join("vmrun.sock");
        // Wakes the thread, which then sees the flag.
        if UnixStream::connect(&socket).is_ok() {
            let _ = self.thread.take().unwrap().join();
        }
        for name in ["vmrun.sock", "vmrun.pid", "vmrun.identity"] {
            let _ = fs::remove_file(self.directory.join(name));
        }
    }
}
