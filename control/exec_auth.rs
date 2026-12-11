//! Resolve exec credentials asynchronously so operation cancellation remains effective.
use crate::model::{Failure, Result};
use base64::Engine;
use kube::Config;
use serde_json::{Value, json};
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncReadExt};

/// Owns the plugin and everything it starts; dropping it ends them all and
/// waits for the plugin. On Windows that is a Job Object; on Unix a process
/// group. Each `Drop` below does the work.
#[cfg(unix)]
struct ProcessGroup(i32);
#[cfg(windows)]
struct ProcessGroup(crate::process_job::Job);
#[cfg(not(any(unix, windows)))]
struct ProcessGroup;

impl ProcessGroup {
    /// Gives up ownership after a plugin that finished normally. Unix leaves
    /// anything the plugin deliberately detached running; a Job Object cannot
    /// let go of its members, so Windows ends any leftover helper.
    fn release(&mut self) {
        #[cfg(unix)]
        {
            self.0 = 0;
        }
    }
}

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        if self.0 > 0 {
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
                // Reap this owned child before reporting cancellation. Tokio's
                // background reaper may otherwise outlive runtime shutdown.
                loop {
                    if libc::waitpid(self.0, std::ptr::null_mut(), 0) >= 0
                        || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                    {
                        break;
                    }
                }
            }
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        // Ends the plugin and its helpers and waits for the plugin. Done here,
        // not left to the job's own drop (which writes to stderr), so the TUI
        // can hold a failure instead of having it land on its screen.
        if let Err(error) = self.0.terminate() {
            crate::query_process::report(format!(
                "cannot terminate authentication plugin job: {error}"
            ));
        }
    }
}

/// Starts the plugin as the leader of a new process group that the returned
/// `ProcessGroup` kills and reaps on drop.
#[cfg(unix)]
fn spawn_owned(
    mut command: tokio::process::Command,
) -> Result<(tokio::process::Child, ProcessGroup)> {
    command.process_group(0);
    let child = command
        .spawn()
        .map_err(|_| failure("cannot start authentication plugin"))?;
    let group = ProcessGroup(child.id().unwrap() as i32);
    Ok((child, group))
}

/// Starts the plugin inside a Job Object that the returned `ProcessGroup`
/// ends on drop. The plugin runs no code before it is in the job.
#[cfg(windows)]
fn spawn_owned(command: tokio::process::Command) -> Result<(tokio::process::Child, ProcessGroup)> {
    let (child, job) = crate::process_job::spawn(command)
        .map_err(|_| failure("cannot start authentication plugin"))?;
    Ok((child, ProcessGroup(job)))
}

/// Fails with `unsupportedOnPlatform` before starting anything: without a
/// process group or job a cancelled plugin's helpers could not be stopped.
#[cfg(not(any(unix, windows)))]
fn spawn_owned(_: tokio::process::Command) -> Result<(tokio::process::Child, ProcessGroup)> {
    Err(Failure::new(
        "unsupportedOnPlatform",
        format!(
            "Kubernetes exec credential plugins are not supported on {}: they need an owned process group",
            crate::platform::CURRENT.name()
        ),
    ))
}

fn failure(message: &str) -> Failure {
    Failure::new("authenticationFailed", message)
}

async fn bounded(reader: impl AsyncRead + Unpin, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| failure("cannot read authentication plugin output"))?;
    if bytes.len() > limit {
        return Err(failure("authentication plugin output is too large"));
    }
    Ok(bytes)
}

pub async fn resolve(config: &mut Config) -> Result<()> {
    resolve_started(config, |_| ()).await
}

/// `resolve`, calling `started` with the plugin's PID once it is running: the
/// seam a test uses to watch the plugin's process tree while it is pending.
async fn resolve_started(config: &mut Config, started: impl FnOnce(u32)) -> Result<()> {
    if config.auth_info.auth_provider.is_some() {
        return Err(failure(
            "legacy auth-provider configuration is unsupported; use exec credentials",
        ));
    }
    let Some(exec) = config.auth_info.exec.take() else {
        return Ok(());
    };
    let version = exec
        .api_version
        .as_deref()
        .filter(|value| {
            matches!(
                *value,
                "client.authentication.k8s.io/v1" | "client.authentication.k8s.io/v1beta1"
            )
        })
        .ok_or_else(|| failure("unsupported exec credential API version"))?;
    let mut spec = json!({"interactive":false});
    if exec.provide_cluster_info {
        spec["cluster"] = serde_json::to_value(
            exec.cluster
                .as_ref()
                .ok_or_else(|| failure("authentication cluster information is missing"))?,
        )
        .map_err(|_| failure("cannot encode authentication cluster information"))?;
    }
    let mut command = tokio::process::Command::new(
        exec.command
            .as_deref()
            .ok_or_else(|| failure("authentication plugin command is missing"))?,
    );
    command.args(exec.args.as_deref().unwrap_or_default());
    for variable in exec.env.as_deref().unwrap_or_default() {
        if let (Some(name), Some(value)) = (variable.get("name"), variable.get("value")) {
            command.env(name, value);
        }
    }
    for name in exec.drop_env.as_deref().unwrap_or_default() {
        command.env_remove(name);
    }
    command.env(
        "KUBERNETES_EXEC_INFO",
        json!({"apiVersion":version,"kind":"ExecCredential","spec":spec}).to_string(),
    );
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(false); // ProcessGroup owns cancellation and reaping.
    let (mut child, mut group) = spawn_owned(command)?;
    started(child.id().unwrap());
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (stdout, _, status) =
        tokio::try_join!(bounded(stdout, 1024 * 1024), bounded(stderr, 8192), async {
            child
                .wait()
                .await
                .map_err(|_| failure("cannot wait for authentication plugin"))
        })?;
    if !status.success() {
        return Err(failure(
            "authentication plugin failed; authenticate outside Hamn",
        ));
    }
    let value: Value =
        serde_json::from_slice(&stdout).map_err(|_| failure("invalid exec credential response"))?;
    if value["apiVersion"] != version || value["kind"] != "ExecCredential" {
        return Err(failure(
            "exec credential response identity does not match the request",
        ));
    }
    let status = value["status"]
        .as_object()
        .ok_or_else(|| failure("exec credential status is missing"))?;
    if let Some(expiry) = status.get("expirationTimestamp") {
        let expiry = expiry
            .as_str()
            .and_then(|text| text.parse::<jiff::Timestamp>().ok())
            .ok_or_else(|| failure("invalid exec credential expiration"))?;
        if expiry <= jiff::Timestamp::now() {
            return Err(failure(
                "authentication plugin returned expired credentials",
            ));
        }
    }
    let token = status
        .get("token")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let certificate = status
        .get("clientCertificateData")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    let key = status
        .get("clientKeyData")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    if certificate.is_some() != key.is_some() || (token.is_none() && certificate.is_none()) {
        return Err(failure(
            "exec credentials require a token or a complete certificate and key",
        ));
    }
    config.auth_info.token = token.map(|value| value.to_owned().into());
    config.auth_info.token_file = None;
    if let (Some(certificate), Some(key)) = (certificate, key) {
        config.auth_info.client_certificate = None;
        config.auth_info.client_key = None;
        config.auth_info.client_certificate_data =
            Some(base64::engine::general_purpose::STANDARD.encode(certificate));
        config.auth_info.client_key_data =
            Some(base64::engine::general_purpose::STANDARD.encode(key).into());
    }
    group.release();
    // Each operation (including each watch snapshot) resolves fresh credentials.
    // Never hand a blocking exec subprocess back to the async HTTP client.
    Ok(())
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::{
        fs,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        path::PathBuf,
        time::{Duration, Instant},
    };
    use windows_sys::Win32::{
        Foundation::{FILETIME, WAIT_OBJECT_0},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, WaitForSingleObject,
            },
        },
    };

    const DEADLINE: Duration = Duration::from_secs(10);

    /// A private directory holding one `.cmd` plugin, removed on every exit.
    struct Plugin(PathBuf);

    impl Plugin {
        fn new(name: &str, script: &str) -> Self {
            let directory =
                std::env::temp_dir().join(format!("hamn-exec-auth-{name}-{}", std::process::id()));
            fs::create_dir_all(&directory).unwrap();
            let plugin = Self(directory);
            fs::write(plugin.path(), format!("@echo off\r\n{script}\r\n")).unwrap();
            plugin
        }

        fn path(&self) -> PathBuf {
            self.0.join("plugin.cmd")
        }

        fn config(&self) -> Config {
            let mut config = Config::new("https://127.0.0.1:6443".parse().unwrap());
            config.auth_info.exec = Some(kube::config::ExecConfig {
                api_version: Some("client.authentication.k8s.io/v1".into()),
                command: Some(self.path().to_string_lossy().into_owned()),
                ..Default::default()
            });
            config
        }
    }

    impl Drop for Plugin {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const CREDENTIAL: &str = r#"echo {"apiVersion":"client.authentication.k8s.io/v1","kind":"ExecCredential","status":{"token":"plugin-token"}}"#;

    /// `resolve`, failing the test instead of hanging when a plugin that
    /// never resumes or never closes its output leaves it pending.
    async fn resolve_by_deadline(config: &mut Config) -> Result<()> {
        tokio::time::timeout(DEADLINE, resolve(config))
            .await
            .expect("the plugin did not finish within the deadline")
    }

    #[tokio::test]
    async fn windows_exec_auth_reads_credential_from_plugin() {
        let plugin = Plugin::new("credential", CREDENTIAL);
        let mut config = plugin.config();
        resolve_by_deadline(&mut config).await.unwrap();
        assert!(config.auth_info.exec.is_none());
        // The token is a secret type; its serialization is the way to read it.
        let auth = serde_json::to_value(&config.auth_info).unwrap();
        assert_eq!(auth["token"], "plugin-token");
    }

    #[tokio::test]
    async fn windows_exec_auth_failed_plugin_reports_failure() {
        let plugin = Plugin::new("failing", "exit 1");
        let failure = resolve_by_deadline(&mut plugin.config()).await.unwrap_err();
        assert_eq!(failure.code, "authenticationFailed");
        assert_eq!(
            failure.message,
            "authentication plugin failed; authenticate outside Hamn"
        );
    }

    /// Set in the child process that runs the held-report scenario.
    const CLEANUP_SCENARIO_ENV: &str = "HAMN_TEST_JOB_CLEANUP_SCENARIO";
    const CLEANUP_SCENARIO_TEST: &str =
        "exec_auth::windows_tests::windows_job_cleanup_failure_scenario_in_child";
    /// Printed by the child once the scenario's assertions passed.
    const CLEANUP_SCENARIO_DONE: &str = "job cleanup scenario done";

    /// While the TUI holds reports, a failure to end the plugin's job is held
    /// for it once, not written over its screen: the group's drop routes it,
    /// and the job's own drop (which writes to stderr) then stays silent.
    /// A write to stderr is seen only from outside the process, so this runs
    /// the scenario in a child copy of this test binary and reads its output.
    #[test]
    fn windows_job_cleanup_failure_is_held_while_reports_are_held() {
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                CLEANUP_SCENARIO_TEST,
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CLEANUP_SCENARIO_ENV, "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + 3 * DEADLINE;
        while child.try_wait().unwrap().is_none() {
            if Instant::now() > deadline {
                let _ = child.kill();
                panic!("the scenario child did not finish in time");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let output = child.wait_with_output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains(CLEANUP_SCENARIO_DONE),
            "scenario failed or did not run:\n{stdout}\n{stderr}"
        );
        for written in [&stdout, &stderr] {
            assert!(
                !written.contains("cannot terminate"),
                "a cleanup failure reached the terminal:\n{written}"
            );
        }
    }

    /// The scenario itself, run only by the test above (`--ignored`).
    #[tokio::test]
    #[ignore = "run in a child process by windows_job_cleanup_failure_is_held_while_reports_are_held"]
    async fn windows_job_cleanup_failure_scenario_in_child() {
        use crate::query_process::{
            hold_reports, release_reports, reports_test_lock, take_reports,
        };
        /// Stops holding even when an assertion fails, so other tests in
        /// this binary write their reports to stderr as usual.
        struct Release;
        impl Drop for Release {
            fn drop(&mut self) {
                release_reports();
            }
        }

        if std::env::var_os(CLEANUP_SCENARIO_ENV).is_none() {
            return;
        }
        let _serial = reports_test_lock();
        let mut command = tokio::process::Command::new("cmd");
        command.args(["/c", "exit 0"]);
        let (mut child, mut group) = spawn_owned(command).unwrap();
        assert!(child.wait().await.unwrap().success());
        group.0.break_job_handle().unwrap();

        hold_reports();
        let _release = Release;
        drop(group);
        let held = take_reports();
        // This child runs no other test, so the list holds nothing else: one
        // entry means the job's own drop did not report the failure again.
        assert_eq!(held.len(), 1, "held reports: {held:?}");
        assert!(
            held[0].starts_with("cannot terminate authentication plugin job: "),
            "held reports: {held:?}"
        );
        println!("{CLEANUP_SCENARIO_DONE}");
    }

    /// The `(pid, image)` of every process that descends from `root`,
    /// however many shells lie between (`start` and batch files add some).
    fn descendants(root: u32) -> Vec<(u32, String)> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
        assert!(!snapshot.is_null() && snapshot as isize != -1);
        // SAFETY: a valid handle that nothing else owns.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        // (pid, parent pid, image name) of every process in the snapshot.
        let mut all = Vec::new();
        let mut more = unsafe { Process32FirstW(snapshot.as_raw_handle(), &mut entry) } != 0;
        while more {
            let length = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
            let name = String::from_utf16_lossy(&entry.szExeFile[..length]);
            all.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
            more = unsafe { Process32NextW(snapshot.as_raw_handle(), &mut entry) } != 0;
        }
        let mut family = vec![root];
        let mut grew = true;
        while grew {
            grew = false;
            for (pid, parent, _) in &all {
                if family.contains(parent) && !family.contains(pid) {
                    family.push(*pid);
                    grew = true;
                }
            }
        }
        all.into_iter()
            .filter(|(pid, _, _)| *pid != root && family.contains(pid))
            .map(|(pid, _, name)| (pid, name))
            .collect()
    }

    /// A handle that can be waited on and asked for its creation time.
    fn open(pid: u32) -> Option<OwnedHandle> {
        let raw = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            )
        };
        // SAFETY: a valid handle that nothing else owns.
        (!raw.is_null()).then(|| unsafe { OwnedHandle::from_raw_handle(raw) })
    }

    fn created(process: &OwnedHandle) -> u64 {
        let zero = FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let ok = unsafe {
            GetProcessTimes(
                process.as_raw_handle(),
                &mut created,
                &mut exited,
                &mut kernel,
                &mut user,
            )
        };
        assert_ne!(ok, 0, "cannot read a process's creation time");
        (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime)
    }

    /// Dropping the pending future while the plugin runs two long `ping`s
    /// must end the plugin before the drop returns, and its helpers soon
    /// after (the job does not wait for descendants).
    #[tokio::test]
    async fn windows_exec_auth_cancel_ends_the_plugin_tree() {
        let plugin = Plugin::new(
            "cancel",
            "start /b ping -n 60 127.0.0.1 >nul\r\nping -n 60 127.0.0.1 >nul",
        );
        let mut config = plugin.config();
        let (leader_tx, leader_rx) = tokio::sync::oneshot::channel();
        let mut pending = Box::pin(resolve_started(&mut config, |pid| {
            // The leader's handle also keeps its PID from being reused.
            leader_tx
                .send((pid, open(pid).expect("the new plugin")))
                .unwrap();
        }));
        let watched = async {
            let (pid, leader) = leader_rx.await.unwrap();
            let leader_created = created(&leader);
            let end = Instant::now() + DEADLINE;
            let helpers = loop {
                let family = descendants(pid);
                // A `ping` is the plugin's own only if it was created after
                // the plugin: an unrelated one may name a recycled parent PID.
                let helpers: Vec<OwnedHandle> = family
                    .iter()
                    .filter(|(_, name)| name.eq_ignore_ascii_case("ping.exe"))
                    .filter_map(|&(pid, _)| open(pid))
                    .filter(|helper| created(helper) >= leader_created)
                    .collect();
                if helpers.len() >= 2 {
                    break helpers;
                }
                assert!(
                    Instant::now() < end,
                    "the plugin (pid {pid}) started {family:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            (leader, helpers)
        };
        let (leader, helpers) = tokio::select! {
            watched = watched => watched,
            result = &mut pending => panic!("the plugin finished: {result:?}"),
        };
        drop(pending);
        // The drop waited for the plugin: it has exited without any further wait.
        assert_eq!(
            unsafe { WaitForSingleObject(leader.as_raw_handle(), 0) },
            WAIT_OBJECT_0,
            "the drop returned before the plugin exited"
        );
        for helper in &helpers {
            let waited = unsafe { WaitForSingleObject(helper.as_raw_handle(), 10_000) };
            assert_eq!(waited, WAIT_OBJECT_0, "a helper outlived the cancel");
        }
    }
}
