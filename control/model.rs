use crate::platform::{CURRENT, Platform};
use clap::Parser;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const LONG_ABOUT: &str = "VM, Docker and Kubernetes console. Run without arguments for TUI, or use --headless <operation> for JSON.\nTo run an image, or an app with a Dockerfile, as a service on macOS: hamn --headless vm schema shows the definition file to write, and hamn --headless vm apply --profile <name> --file <file> --start --yes starts it.\nvm stop keeps the disks and settings; a stopped service refuses connections until the next vm start.\nvm delete preserves the VM disk and Docker data of a Docker VM; of a service it preserves the data disk and settings, not the root disk. vm delete --purge permanently deletes one profile with every disk. vm reset permanently deletes one profile's VM disk; a service keeps its data disk. system uninstall permanently removes all Hamn data.\nvm start refuses a new VM that the host's memory, load or battery cannot take; HAMN_ADMISSION_* environment variables set the limits.";
/// The `vm` operations of Linux are those of a service.
const LONG_ABOUT_LINUX: &str = "VM, Docker and Kubernetes console. Run without arguments for TUI, or use --headless <operation> for JSON.\nTo run an image, or an app with a Dockerfile, as a service on Linux: hamn --headless vm schema shows the definition file to write, and hamn --headless vm apply --profile <name> --file <file> --start --yes starts it. A service is a container of this computer's Docker Engine; Hamn manages no VM here.\nvm stop keeps the contents and settings; a stopped service refuses connections until the next vm start.\nvm delete preserves the data volume and settings of a service, not its container. vm delete --purge permanently deletes one service with its data volume. vm delete --forget removes what Hamn keeps of a service whose Docker Engine is gone. vm reset permanently deletes every file outside the data volume.\nvm start refuses a service that the memory of this computer cannot take; HAMN_ADMISSION_MEMORY_RESERVE_MIB keeps some of it free.";
const LONG_ABOUT_WINDOWS: &str = "VM, Docker and Kubernetes console. Run without arguments for TUI, or use --headless <operation> for JSON.\nTo run an image, or an app with a Dockerfile, as a service on Windows: hamn --headless vm schema shows the definition file to write, and hamn --headless vm apply --profile <name> --file <file> --start --yes starts it. A service is a container of a Docker Engine: image.profile default is that of Windows, and the name of a WSL 2 distribution is that of the engine in it. vm list, status, start and stop are also for the WSL distributions; a name that a service has means the service.\nvm stop keeps the contents and settings; a stopped service refuses connections until the next vm start.\nvm delete preserves the data volume and settings of a service, not its container. vm delete --purge permanently deletes one service with its data volume. vm delete --forget removes what Hamn keeps of a service whose Docker Engine is gone. vm reset permanently deletes every file outside the data volume.\nvm start refuses a service that the memory of this computer cannot take; HAMN_ADMISSION_MEMORY_RESERVE_MIB keeps some of it free.";
fn long_about(platform: Platform) -> &'static str {
    match platform {
        Platform::MacVm => LONG_ABOUT,
        Platform::LinuxHost => LONG_ABOUT_LINUX,
        Platform::Wsl => LONG_ABOUT_WINDOWS,
    }
}
/// The help of an argument that means only a service outside of macOS.
fn help(container: &'static str, macos: &'static str) -> &'static str {
    if CURRENT == Platform::MacVm { macos } else { container }
}
fn profile_help() -> &'static str {
    if CURRENT == Platform::Wsl {
        return "Name of the service or WSL distribution: the name in vm list";
    }
    help("Name of the service: the name in vm list", "Name of the VM, a Docker VM or a service: the name in vm list")
}

#[derive(Clone, Debug, Default, Parser, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[command(name = "hamn", version = crate::platform::version(), about = "VM, Docker and Kubernetes console",
    long_about = long_about(CURRENT),
    after_help = "Operations and their arguments: hamn --headless capabilities (about 65 KB of JSON on one line; data.operations has an entry for each). For a service, vm schema and this help are enough.")]
pub struct Request {
    #[arg(long)]
    pub uid: Option<String>,
    #[arg(long)]
    pub container: Option<String>,
    #[arg(long)]
    pub previous: bool,
    #[arg(long, help = "Run one operation and print its result as JSON")]
    pub headless: bool,
    #[arg(num_args = 1..=4, help = "The operation, such as vm status; docker and k8s operations take the name of the resource after it")]
    pub words: Vec<String>,
    #[arg(long, help = profile_help())]
    pub profile: Option<String>,
    #[cfg_attr(target_os = "macos", arg(skip))]
    #[cfg_attr(not(target_os = "macos"), arg(long, help = "Target the Docker Engine at DOCKER_HOST or the OS default endpoint"))]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub host_engine: bool,
    #[arg(long)]
    pub context: Option<String>,
    #[arg(
        long,
        help = "Docker CLI configuration directory for an explicit Docker context"
    )]
    pub docker_config: Option<String>,
    #[arg(long)]
    pub namespace: Option<String>,
    #[arg(long)]
    pub kubeconfig: Option<String>,
    #[arg(long, help = "Confirm mutations, including system upgrade")]
    pub yes: bool,
    #[arg(long, help = "Virtual CPUs of a Docker VM")]
    pub cpu: Option<u32>,
    #[arg(long, help = "Memory of a Docker VM in GiB")]
    pub memory: Option<u32>,
    #[arg(long, help = "Disk capacity of a Docker VM in GiB")]
    pub disk: Option<u32>,
    #[arg(
        long,
        value_name = "BOOL",
        action = clap::ArgAction::Set,
        help = "Only false, for vm create and vm configure: clears the rosetta: true an earlier Hamn stored, since Rosetta support was removed"
    )]
    pub rosetta: Option<bool>,
    #[arg(long)]
    pub replicas: Option<u32>,
    #[arg(long, help = "New archive file for vm diagnostics")]
    pub path: Option<String>,
    // The vm apply arguments are left out of the worker request unless
    // they are set, so that every other request keeps its form.
    #[arg(long, help = help("Definition file for vm apply (see vm schema)", "Definition file for vm apply, of a service (see vm schema) or a Docker VM"))]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[arg(
        long,
        help = "Report what vm apply would change without writing; no --yes required"
    )]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub dry_run: bool,
    #[arg(
        long,
        help = "With vm apply: start the service, replacing the running version, and go back to that one if the new one does not answer"
    )]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub start: bool,
    /// The image that was built for a vm apply. Only the frontend sets it, for
    /// its worker.
    #[arg(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub built: Option<BuiltImage>,
    // Left out of the worker request unless set, as the vm apply arguments.
    #[arg(
        long,
        help = help(
            "Permanently delete the service with vm delete: its container, its data volume and its settings",
            "Permanently delete the profile with vm delete: every disk, its settings and everything in the VM"
        )
    )]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub purge: bool,
    // macOS has no engine that can be gone.
    #[cfg_attr(target_os = "macos", arg(hide = true))]
    #[arg(
        long,
        help = "With vm delete: remove what Hamn keeps of a service whose Docker Engine is gone, without asking an engine, and name what may be left there"
    )]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub forget: bool,
    // vm up and vm down select their VM by this directory, not by --profile.
    // Left out of the worker request unless set, as the vm apply arguments.
    #[cfg_attr(not(target_os = "macos"), arg(hide = true))]
    #[arg(
        long,
        help = "Absolute workspace path for vm up, vm down or vm access. For vm access, . selects the current directory"
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[cfg_attr(not(target_os = "macos"), arg(hide = true))]
    #[arg(long, help = "Share only the workspace with vm up, not its git directory")]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub no_git_mount: bool,
    #[arg(
        long,
        help = "Release manifest URL for system upgrade (defaults to latest stable)"
    )]
    pub manifest: Option<String>,
    #[arg(long, help = "Read release metadata only for system upgrade")]
    pub check: bool,
    #[arg(
        long,
        help = "Reinstall the same host release for system upgrade; never downgrade"
    )]
    pub force: bool,
    #[arg(long)]
    pub follow: bool,
    #[arg(long, help = "Repeat a read every 2 seconds")]
    pub watch: bool,
    #[arg(long)]
    pub all_namespaces: bool,
    #[arg(long, default_value_t = 200, help = "How many of the last log lines to show")]
    pub tail: u32,
    #[arg(long, default_value_t = 600, help = "Time limit of the operation in seconds")]
    pub timeout: u64,
    #[arg(long)]
    pub name: Option<String>,
    /// The profile is known to be a service: `impact` then says what the
    /// operation does to one. Only the TUI sets it, for its confirmation.
    #[arg(skip)]
    #[serde(skip)]
    pub service: bool,
}

/// An image built from a definition, with the versions of the definition file
/// and of the stored service that the build worked from: vm apply refuses when
/// one of them is another by now (core/control.h).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BuiltImage {
    /// "sha256:" and 64 hexadecimal digits.
    pub image_id: String,
    /// Empty when there was no service.
    pub expected_version: String,
    pub definition_version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Failure {
    pub code: String,
    pub message: String,
    /// What a caller needs to act on the failure, beyond the message:
    /// the refusal object of core/admission.h with `admissionRefused`, what
    /// the C core returned beside a failed `vm apply` or service start, and
    /// the same members for a failed image build (core/control.h).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl Failure {
    pub fn new(code: &str, message: impl ToString) -> Self {
        Self {
            code: code.into(),
            message: message.to_string(),
            details: None,
        }
    }
}

pub type Result<T> = std::result::Result<T, Failure>;

/// Whether a row of `vm list`, or a `vm status`, is a service (kind Service):
/// a VM that runs one image, without a Docker Engine, SSH or shares.
pub fn is_service(row: &Value) -> bool {
    row["kind"] == "Service"
}

/// The refusal of an operation that needs the Docker Engine of `profile`.
pub fn no_docker(profile: &str) -> Failure {
    Failure::new("invalidRequest", format!("profile {profile} is a service, and a service VM has no Docker"))
}

// Both frontends and capabilities use this registry.
pub const OPERATIONS: &[(&str, bool)] = &[
    ("vm list", false),
    ("vm access", false),
    ("vm status", false),
    ("vm create", true),
    ("vm configure", true),
    ("vm apply", true),
    ("vm start", true),
    ("vm stop", true),
    ("vm delete", true),
    ("vm reset", true),
    ("vm up", true),
    ("vm down", true),
    ("vm logs", false),
    ("vm schema", false),
    ("vm diagnostics", true),
    ("vm env", false),
    ("system upgrade", true),
    ("system uninstall", true),
    ("docker containers list", false),
    ("docker containers inspect", false),
    ("docker containers logs", false),
    ("docker containers stats", false),
    ("docker containers start", true),
    ("docker containers stop", true),
    ("docker containers restart", true),
    ("docker containers delete", true),
    ("docker images list", false),
    ("docker volumes list", false),
    ("docker networks list", false),
    ("k8s contexts list", false),
    ("k8s namespaces list", false),
    ("k8s namespaces inspect", false),
    ("k8s pods list", false),
    ("k8s pods inspect", false),
    ("k8s pods logs", false),
    ("k8s pods delete", true),
    ("k8s deployments list", false),
    ("k8s deployments inspect", false),
    ("k8s deployments scale", true),
    ("k8s deployments restart", true),
    ("k8s statefulsets list", false),
    ("k8s statefulsets inspect", false),
    ("k8s statefulsets scale", true),
    ("k8s statefulsets restart", true),
    ("k8s daemonsets list", false),
    ("k8s daemonsets inspect", false),
    ("k8s daemonsets restart", true),
    ("k8s services list", false),
    ("k8s services inspect", false),
    ("k8s nodes list", false),
    ("k8s nodes inspect", false),
    ("k8s events list", false),
    ("k8s events inspect", false),
    ("k8s jobs list", false),
    ("k8s jobs inspect", false),
    ("k8s cronjobs list", false),
    ("k8s cronjobs inspect", false),
    ("k8s ingresses list", false),
    ("k8s ingresses inspect", false),
    ("k8s pvcs list", false),
    ("k8s pvcs inspect", false),
];

impl Request {
    pub fn normalize(&mut self) -> Result<()> {
        if self.words.len() == 4 {
            if self.name.is_some() {
                return Err(Failure::new("invalidRequest", "name specified twice"));
            }
            self.name = self.words.pop();
        }
        Ok(())
    }
    pub fn operation(&self) -> String {
        self.words.join(" ")
    }
    /// Whether the operation answers with a stream of log events. `vm logs`
    /// is one answer, as every other `vm` operation.
    pub fn streams_logs(&self) -> bool {
        self.words.len() > 2 && self.words.last().is_some_and(|word| word == "logs")
    }
    /// `vm up` and `vm down` select their VM by `--workspace`, not `--profile`.
    pub fn selects_workspace(&self) -> bool {
        matches!(self.operation().as_str(), "vm up" | "vm down")
    }
    pub fn mutates(&self) -> bool {
        if self.check
            && matches!(
                self.operation().as_str(),
                "system upgrade"
            )
        {
            return false;
        }
        if self.dry_run && self.operation() == "vm apply" {
            return false;
        }
        OPERATIONS
            .iter()
            .any(|(op, mutation)| *op == self.operation() && *mutation)
    }
    pub fn impact(&self) -> String {
        // Only a service can be started with vm apply.
        self.impact_on(CURRENT)
    }
    fn impact_on(&self, platform: Platform) -> String {
        match self.service_impact(platform).filter(|_| self.service || self.start) {
            Some(impact) => impact.into(),
            None => self.impact_for(platform),
        }
    }
    /// As `impact`, for an operation on a service whose effect differs from
    /// that on a Docker VM.
    pub fn service_impact(&self, platform: Platform) -> Option<&'static str> {
        let operation = self.operation();
        if platform != Platform::MacVm {
            return Some(match operation.as_str() {
                "vm apply" if self.start => "Build or find the image, then replace the service with this version and start it. The running version answers until then; at the replacement its open connections end. If the new version does not answer, the previous settings and container come back, and what the new one wrote to the data volume stays. If the image, rootGiB, command, args, connects, env, secretEnv or the place of the data is another one, the container is replaced: every file written outside the data volume is lost. The values of env and secretEnv can be read with docker inspect.",
                "vm apply" => "Create the service or replace the settings of a stopped one with the definition file; settings the file omits return to their defaults. The Docker Engine of this computer builds or finds the image and must run. If the image, rootGiB, command, args, connects, env, secretEnv or the place of the data is another one, the container is replaced: every file written outside the data volume is lost. The values of env and secretEnv can be read with docker inspect. Without --start the service is not started, and a running one is refused; with --start a running one is replaced.",
                "vm start" => "Start the service, wait until it answers, and open its address. The services it connects to are opened first. With idleSeconds it sleeps when unused, and a connection wakes it.",
                "vm status" => "Read the state without changing it or waking the service: running, asleep (the next connection wakes it), stopped (connections are refused until vm start), closed (its address was lost, and vm start opens it again), starting, stopping or unknown.",
                "vm stop" => "Stop the service: its open connections end, and until the next vm start new ones are refused and do not wake it. Its container, data volume and settings are kept.",
                "vm delete" if self.purge => "Stop the service and permanently delete it: its settings, stored secrets, logs, container and data volume with everything on it. Its open connections end.",
                "vm delete" if self.forget => "Close the address of the service and permanently delete its settings, stored secrets, logs and records, without asking the Docker Engine. Its open connections end. If that engine is still there, the container may go on running, and it, its network and its data volume stay; the answer names them.",
                "vm delete" => "Stop the service and remove it from active listings, with its container: every file written outside the data volume is lost. Its open connections end. Its data volume and settings are kept, and vm apply brings it back.",
                "vm reset" => "Stop the service and replace its container with a new one of its image: every file written outside the data volume is lost. Its open connections end. Its data volume and settings are kept.",
                "vm list" if platform == Platform::Wsl => "List the services, and the installed WSL distributions with their versions. The address of a service that was removed without vm delete is closed first; nothing else changes.",
                "vm list" => "List the services. The address of one that was removed without vm delete is closed first; nothing else changes.",
                _ => return None,
            });
        }
        Some(match operation.as_str() {
            "vm apply" if self.start => "Build or find the image, then replace the service with this version and start it. The running version answers until then; at the replacement its open connections end. If the new version does not answer, the previous settings and root disk come back, and what the new one wrote to the data disk stays. If the image or rootGiB is another one, the root disk is replaced: every file written outside the data disk is lost.",
            "vm apply" => "Create the service or replace the settings of a stopped one with the definition file; settings the file omits return to their defaults. The Docker VM of image.profile builds and converts the image and must run. If the image or rootGiB is another one, the root disk is replaced: every file written outside the data disk is lost. Without --start the service is not started, and a running one is refused; with --start a running one is replaced.",
            "vm start" => "Start the service, wait until it answers, and open its address. The services it connects to are opened first. With idleSeconds it sleeps when unused, and a connection wakes it.",
            "vm status" => "Read the state without changing it or waking the service: running, asleep (the next connection wakes it), stopped (connections are refused until vm start), starting, stopping or unknown.",
            "vm stop" => "Stop the service: its open connections end, and until the next vm start new ones are refused and do not wake it. Its data disk and settings are kept.",
            "vm delete" if self.purge => "Stop the service and permanently delete it: its settings, stored secrets, logs, root disk and data disk with everything on it. Its open connections end.",
            "vm delete" => "Stop the service and remove it from active listings, with its root disk. Its open connections end. Its data disk and settings are kept, and vm apply brings it back.",
            "vm reset" => "Stop the service and replace its root disk with a new copy of its image: every file written outside the data disk is lost. Its open connections end. Its data disk and settings are kept.",
            _ => return None,
        })
    }
    pub(crate) fn impact_for(&self, platform: Platform) -> String {
        use Platform::*;
        // What a distribution has too, `service_impact` says of a service.
        let of_both = platform == Wsl && matches!(self.operation().as_str(), "vm start" | "vm stop" | "vm status");
        if platform != MacVm && !of_both && let Some(impact) = self.service_impact(platform) {
            return impact.into();
        }
        match (platform, self.operation().as_str()) {
            (Wsl, "vm start") => return "Start the WSL 2 distribution and leave a sleep process running until it stops.".into(),
            (Wsl, "vm stop") => return "Terminate the selected WSL 2 distribution and all processes in it. Services that run in it are stopped first, and stay off until the next connection or vm start.".into(),
            _ => {}
        }
        match self.operation().as_str() {
            "vm create" => "Create a profile and its VM configuration.".into(),
            "vm configure" => "Change the stopped VM's CPU, memory or disk settings.".into(),
            "vm apply" => "Create the profile or replace its stopped VM's configuration with the definition file; settings the file omits return to their defaults. The VM is not started or stopped.".into(),
            "vm start" => "Start the VM.".into(),
            "vm stop" => "Stop the VM and interrupt its running containers.".into(),
            "vm delete" if self.purge => "Stop the VM and permanently delete the profile: its settings, logs and disk with every container, image, volume and file inside the VM. Shared host directories are kept.".into(),
            "vm delete" => "Stop and remove the profile from active listings. Its disk and Docker data are preserved.".into(),
            "vm reset" => "Stop the VM and permanently delete its disk: every container, image, volume and file inside the VM. The next start creates a new disk from the signed guest image; the profile settings and shared host directories are kept.".into(),
            "vm up" => format!("Start the workspace's VM, creating its profile first when it has none. A new profile shares the workspace writable at its own path{}, and not the home directory; one that cannot start is removed again.", if self.no_git_mount { "" } else { " and its git directory read-only" }),
            "vm down" if self.purge => "Stop the workspace's VM and permanently delete its profile: its settings, logs and disk with every container, image, volume and file inside the VM. The workspace and its git directory are kept.".into(),
            "vm down" => "Stop the workspace's VM and interrupt its running containers. Its disk and Docker data are preserved.".into(),
            "vm list" => "List the profiles. Each profile that vm up made whose workspace path no longer exists and whose VM is stopped is permanently deleted first, with its disk and Docker data; no other profile changes.".into(),
            "vm access" => "Show this user's profiles, verified workspaces, configured VM capacity and shares, and readable Docker resources. Use --workspace . for an agent's current directory. Does not start or reclaim VMs or grant agent permissions.".into(),
            "vm logs" => "Show the last lines that a service printed. Reads files only, and does not wake the service.".into(),
            "vm schema" => "Show the JSON Schema of a service definition, with an example. Reads no profile.".into(),
            "vm diagnostics" =>"Write a redacted diagnostic archive to the selected path.".into(),
            "system upgrade" => "Download and publish a verified Hamn release and managed guest image.".into(),
            "system uninstall" => "Permanently remove ALL Hamn profiles, VM disks, Docker data and the managed installation.".into(),
            "docker containers delete" => "Delete the selected container. Its named and anonymous volumes are preserved.".into(),
            "docker containers start" => "Start the selected container.".into(),
            "docker containers stop" => "Stop the selected container and interrupt its workload.".into(),
            "docker containers restart" => "Restart the selected container and interrupt its workload.".into(),
            "k8s pods delete" => "Delete the selected Pod. Its controller may create a replacement.".into(),
            _ if self.words.last().is_some_and(|v| v == "scale") => format!("Set the selected workload to {} replicas; Pods may be created or terminated.", self.replicas.unwrap_or(0)),
            _ if self.words.last().is_some_and(|v| v == "restart") => "Request a rolling restart of the selected workload's Pods.".into(),
            _ => "Read the selected resource without changing it.".into(),
        }
    }
    pub fn validate(&self) -> Result<()> {
        self.validate_for(crate::platform::CURRENT)
    }
    fn validate_for(&self, platform: crate::platform::Platform) -> Result<()> {
        let invalid = |message| Failure::new("invalidRequest", message);
        if !OPERATIONS.iter().any(|(op, _)| *op == self.operation()) {
            // `vm status work`: a profile-taking VM operation followed by a word.
            let positional_profile = self.words.len() > 2
                && self.words[0] == "vm"
                && self.words[1] != "list"
                && OPERATIONS
                    .iter()
                    .any(|(op, _)| *op == self.words[..2].join(" "));
            return Err(invalid(if positional_profile && self.words[1] == "apply" {
                "unknown operation; pass the profile definition with --file <path> and the profile with --profile <name>, not a positional word"
            } else if positional_profile && matches!(self.words[1].as_str(), "up" | "down") {
                "unknown operation; pass the workspace with --workspace <absolute path>, not a positional word"
            } else if positional_profile {
                "unknown operation; select the VM profile with --profile <name>, not a positional word"
            } else {
                "unknown operation; use --headless capabilities"
            }));
        }
        if self.timeout == 0 || self.timeout > 3600 || self.tail > 10000 {
            return Err(invalid("timeout must be 1..3600 seconds and tail <= 10000"));
        }
        if self.mutates() && !self.yes {
            return Err(invalid("mutation requires --yes"));
        }
        let access = self.operation() == "vm access";
        if access {
            if self.profile.is_some() && self.workspace.is_some() {
                return Err(invalid("vm access accepts either --workspace or --profile"));
            }
            if let Some(path) = &self.workspace {
                if path != "." && (!path.starts_with('/') || path.contains('\0')) {
                    return Err(invalid("vm access requires an absolute --workspace path or ."));
                }
            }
            if self.context.is_some() || self.name.is_some() || self.cpu.is_some()
                || self.memory.is_some() || self.disk.is_some()
            {
                return Err(invalid("vm access reads Hamn profiles only, with no resource overrides"));
            }
        } else if self.selects_workspace() {
            if self.profile.is_some() {
                return Err(invalid(
                    "vm up and vm down select the VM with --workspace, not --profile",
                ));
            }
            match self.workspace.as_deref() {
                None => {
                    return Err(invalid(
                        "vm up and vm down require --workspace <absolute path>",
                    ));
                }
                Some(path) if !path.starts_with('/') || path.contains('\0') => {
                    return Err(invalid("--workspace must be an absolute path"));
                }
                Some(_) => {}
            }
        } else if self.workspace.is_some() {
            return Err(invalid(
                "--workspace is only supported for vm up, vm down and vm access",
            ));
        }
        if self.no_git_mount && self.operation() != "vm up" {
            return Err(invalid("--no-git-mount is only supported for vm up"));
        }
        if self.words.first().is_some_and(|word| word == "vm")
            && !matches!(self.operation().as_str(), "vm list" | "vm access" | "vm schema")
            && !self.selects_workspace()
            && self.profile.is_none()
        {
            return Err(invalid(
                "an explicit --profile is required; list profiles with: hamn --headless vm list",
            ));
        }
        let docker = self.words[0] == "docker";
        let profile_engine = platform == crate::platform::Platform::MacVm;
        if self.host_engine && (!docker || profile_engine || self.context.is_some()) {
            return Err(invalid("--host-engine requires host Docker without --context"));
        }
        if docker && !profile_engine {
            if self.profile.is_some() {
                return Err(invalid("Docker does not use VM profiles on this platform; use --host-engine or --context"));
            }
            if self.mutates() && !self.host_engine && self.context.is_none() {
                return Err(invalid("Docker changes require --host-engine or --context"));
            }
        } else if docker && (self.profile.is_some() == self.context.is_some()) {
            return Err(invalid(if self.profile.is_some() {
                "Docker requires exactly one explicit --profile or --context"
            } else {
                "Docker requires exactly one explicit --profile or --context; list profiles with: hamn --headless vm list"
            }));
        }
        if self.docker_config.is_some()
            && (!self.words.first().is_some_and(|word| word == "docker") || self.context.is_none())
        {
            return Err(invalid(
                "--docker-config requires a Docker operation with --context",
            ));
        }
        if self
            .docker_config
            .as_ref()
            .is_some_and(|path| path.is_empty() || path.contains('\0'))
        {
            return Err(invalid("invalid Docker configuration directory"));
        }
        if self.words.first().is_some_and(|word| word == "docker")
            && self.context.as_ref().is_some_and(|context| {
                context.is_empty()
                    || context.chars().count() > 253
                    || context.chars().any(char::is_control)
            })
        {
            return Err(invalid("invalid context name"));
        }
        if (self.check || self.force)
            && !matches!(
                self.operation().as_str(),
                "system upgrade"
            )
        {
            return Err(invalid(
                "--check and --force are only supported for system upgrade",
            ));
        }
        if self.check && self.force {
            return Err(invalid("--check conflicts with --force"));
        }
        if self.rosetta.is_some()
            && !matches!(self.operation().as_str(), "vm create" | "vm configure")
        {
            return Err(invalid(
                "--rosetta is only supported for vm create and vm configure",
            ));
        }
        if self.rosetta == Some(true) {
            return Err(invalid(
                "Rosetta support was removed; --rosetta accepts only false",
            ));
        }
        if self.purge && !matches!(self.operation().as_str(), "vm delete" | "vm down") {
            return Err(invalid("--purge is only supported for vm delete and vm down"));
        }
        if self.forget && (platform == Platform::MacVm || self.operation() != "vm delete") {
            return Err(invalid("--forget is only supported for vm delete on Linux and Windows"));
        }
        if self.forget && self.purge {
            return Err(invalid("--forget asks no Docker Engine, so it cannot be combined with --purge"));
        }
        let apply = self.operation() == "vm apply";
        if !apply && (self.file.is_some() || self.dry_run || self.start) {
            return Err(invalid(
                "--file, --dry-run and --start are only supported for vm apply",
            ));
        }
        if self.start && self.dry_run {
            return Err(invalid(
                "--start cannot be combined with --dry-run, which starts nothing and says the same without it",
            ));
        }
        if apply {
            match self.file.as_deref() {
                None | Some("") => return Err(invalid("vm apply requires --file <path>")),
                Some("-") => {
                    return Err(invalid(
                        "vm apply reads a regular file; standard input (-) is not supported",
                    ));
                }
                Some(path) if path.contains('\0') => {
                    return Err(invalid("invalid profile definition path"));
                }
                Some(_) => {}
            }
            if self.cpu.is_some() || self.memory.is_some() || self.disk.is_some() {
                return Err(invalid(
                    "--cpu, --memory and --disk cannot be combined with vm apply; the definition file holds every setting",
                ));
            }
            // A dry run is not a mutation, and is still one answer.
            if self.watch || self.follow {
                return Err(invalid("vm apply cannot be repeated or streamed"));
            }
        }
        if let Some(profile) = &self.profile {
            if !profile_name_ok(profile, platform == crate::platform::Platform::Wsl) {
                return Err(invalid("invalid profile name"));
            }
        }
        if self.words.first().is_some_and(|v| v == "k8s")
            && self.words.get(1).is_none_or(|v| v != "contexts")
            && self.context.is_none()
        {
            return Err(invalid("an explicit --context is required"));
        }
        if self.mutates() && self.all_namespaces {
            return Err(invalid("mutations cannot target all namespaces"));
        }
        if self.all_namespaces && self.words.last().is_none_or(|v| v != "list") {
            return Err(invalid("--all-namespaces is only supported for lists"));
        }
        if self.namespace.as_ref().is_some_and(|v| {
            v.is_empty()
                || v.len() > 63
                || v.starts_with('-')
                || v.ends_with('-')
                || !v
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
        }) {
            return Err(invalid("invalid Kubernetes namespace"));
        }
        if self.mutates() && (self.watch || self.follow) {
            return Err(invalid("mutations cannot be repeated or streamed"));
        }
        if self.follow && (self.watch || self.words.last().is_none_or(|word| word != "logs")) {
            return Err(invalid(
                "--follow is only supported for logs and cannot be combined with --watch",
            ));
        }
        if self.follow && self.operation() == "vm logs" {
            return Err(invalid("vm logs reads the last lines and does not follow; repeat it with --watch"));
        }
        if self.tail == 0 && self.operation() == "vm logs" {
            return Err(invalid("vm logs requires --tail 1..10000"));
        }
        if self.mutates()
            && self.words.first().is_some_and(|v| v == "k8s")
            && self.namespace.as_ref().is_none_or(|v| v.is_empty())
        {
            return Err(invalid("Kubernetes mutations require --namespace"));
        }
        if [self.cpu, self.memory, self.disk].contains(&Some(0)) {
            return Err(invalid("VM resource values must be positive"));
        }
        if self.name.as_ref().is_some_and(|n| {
            n.is_empty()
                || n.len() > 253
                || !n
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
        }) {
            return Err(invalid("invalid resource name"));
        }
        if self.words.last().is_some_and(|v| {
            matches!(
                v.as_str(),
                "inspect" | "logs" | "stats" | "scale" | "restart" | "delete" | "stop" | "start"
            )
        }) && matches!(
            self.words.first().map(String::as_str),
            Some("docker" | "k8s")
        ) && self.name.as_ref().is_none_or(|n| n.is_empty())
        {
            return Err(invalid("--name is required"));
        }
        if self.words.last().is_some_and(|v| v == "scale") && self.replicas.is_none() {
            return Err(invalid("scale requires --replicas"));
        }
        Ok(())
    }
    pub fn target(&self) -> Value {
        let mut target = json!({"profile":self.profile,"workspace":self.workspace,"context":self.context,
            "namespace":self.namespace,"name":self.name,"dockerConfig":self.docker_config});
        if self.host_engine {
            target["hostEngine"] = true.into();
        }
        target
    }
}

/// Whether `name` may be a `--profile`: 1 to 63 ASCII letters, digits, `-`
/// and `_`, and not `cache`. With `allow_dot` (Windows, where a profile
/// names a WSL distribution) `.` is allowed too, as WSL allows it
/// (microsoft/WSL `LxssUserSession.cpp`, `s_ValidateDistroName`:
/// `^[a-zA-Z0-9._-]{1,N}$`); the whole name `.` or `..` is still refused.
fn profile_name_ok(name: &str, allow_dot: bool) -> bool {
    !name.is_empty()
        && name.len() < 64
        && name != "cache"
        && name != "."
        && name != ".."
        && name.bytes().all(|c| {
            c.is_ascii_alphanumeric() || c == b'-' || c == b'_' || (allow_dot && c == b'.')
        })
}

pub fn envelope(request: &Request, id: &str, result: Result<Value>) -> Value {
    let (data, error) = match result {
        Ok(data) => (data, Value::Null),
        Err(error) => (Value::Null, json!(error)),
    };
    json!({"schemaVersion":1,"requestId":id,"ok":error.is_null(),
        "target":request.target(),"data":data,"error":error})
}

#[cfg(test)]
mod platform {
    use super::*;
    use crate::platform::Platform::*;

    #[test]
    fn host_reads_need_no_profile_and_writes_need_a_single_explicit_engine() {
        for os in [LinuxHost, Wsl] {
            let mut request = Request::try_parse_from(["hamn", "--headless", "docker", "containers", "list"]).unwrap();
            request.validate_for(os).unwrap();
            request.words[2] = "stop".into();
            request.name = Some("web".into());
            request.yes = true;
            assert!(request.validate_for(os).is_err());
            request.profile = Some("Ubuntu-24.04".into());
            assert!(request.validate_for(os).is_err());
            request.profile = Some("default".into());
            assert!(request.validate_for(os).is_err());
            request.profile = None;
            request.host_engine = true;
            request.validate_for(os).unwrap();
            assert!(request.validate_for(MacVm).is_err());
            request.yes = false;
            assert!(request.validate_for(os).is_err());
            request.yes = true;
            request.context = Some("remote".into());
            assert!(request.validate_for(os).is_err());
            request.host_engine = false;
            request.validate_for(os).unwrap();
            request.words = vec!["vm".into(), "list".into()];
            request.host_engine = true;
            assert!(request.validate_for(os).is_err());
        }
    }

    #[test]
    fn help_offers_workspace_selection_only_on_macos() {
        let help = Request::try_parse_from(["hamn", "--help"]).unwrap_err().to_string();
        for flag in ["--workspace", "--no-git-mount", "vm access"] {
            assert_eq!(help.contains(flag), cfg!(target_os = "macos"), "{help}");
        }
        assert_eq!(help.contains("--host-engine"), !cfg!(target_os = "macos"));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn host_engine_flag_is_an_explicit_docker_target() {
        let mut r = Request::try_parse_from([
            "hamn", "--headless", "docker", "containers", "stop", "web", "--host-engine", "--yes",
        ]).unwrap();
        r.normalize().unwrap();
        r.validate().unwrap();
        assert_eq!(r.target()["hostEngine"], true);
    }

    fn impact(operation: &str, platform: Platform) -> String {
        Request { words: operation.split(' ').map(Into::into).collect(), ..Default::default() }.impact_for(platform)
    }

    /// Requirements 6.7 and 12.18: what a container loses and shows.
    #[test]
    fn linux_says_what_an_operation_does_to_a_container() {
        for operation in ["vm apply", "vm start", "vm stop", "vm status", "vm list", "vm logs", "vm delete", "vm reset"] {
            let text = impact(operation, LinuxHost);
            assert!(text.contains("service"), "{operation}: {text}");
            assert!(!text.contains("VM") && !text.contains(" disk"), "{operation}: {text}");
        }
        let apply = impact("vm apply", LinuxHost);
        for part in ["env, secretEnv", "every file written outside the data volume is lost", "docker inspect"] {
            assert!(apply.contains(part), "{part}: {apply}");
        }
        let replace = Request { words: vec!["vm".into(), "apply".into()], start: true, ..Default::default() };
        for part in ["open connections end", "previous settings and container come back", "docker inspect"] {
            assert!(replace.impact_for(LinuxHost).contains(part), "{part}");
        }
        let delete = Request { words: vec!["vm".into(), "delete".into()], ..Default::default() };
        assert!(delete.impact_for(LinuxHost).contains("Its data volume and settings are kept"));
        let purge = Request { purge: true, ..delete };
        assert!(purge.impact_for(LinuxHost).contains("permanently delete it"));
        assert!(purge.impact_for(LinuxHost).contains("data volume with everything on it"));
        let forget = Request { purge: false, forget: true, ..purge };
        assert!(forget.impact_for(LinuxHost).contains("without asking the Docker Engine"));
        // What Linux refuses, and other systems, keep their words.
        assert_eq!(impact("vm create", LinuxHost), impact("vm create", MacVm));
    }

    /// Requirements 15.4 and 15.9.
    #[test]
    fn windows_says_whom_an_operation_is_for() {
        for operation in ["vm apply", "vm logs", "vm delete", "vm reset"] {
            assert_eq!(impact(operation, Wsl), impact(operation, LinuxHost), "{operation}");
        }
        for (operation, distribution, service) in [
            ("vm start", "leave a sleep process running", "open its address"),
            ("vm stop", "stopped first, and stay off", "Its container, data volume and settings are kept"),
        ] {
            let request = Request { words: operation.split(' ').map(Into::into).collect(), ..Default::default() };
            assert!(request.impact_on(Wsl).contains(distribution) && request.impact_on(Wsl).contains("WSL 2 distribution"));
            let of_service = Request { service: true, ..request };
            assert!(of_service.impact_on(Wsl).contains(service) && !of_service.impact_on(Wsl).contains("WSL"));
        }
        assert!(impact("vm list", Wsl).contains("the services, and the installed WSL distributions"));
        assert!(!impact("vm list", LinuxHost).contains("WSL"));
    }

    /// Requirement 13.28.
    #[test]
    fn forget_belongs_to_vm_delete_where_an_engine_can_be_gone() {
        let request = |words: &str| Request {
            words: words.split(' ').map(Into::into).collect(),
            profile: Some("web".into()),
            forget: true,
            yes: true,
            timeout: 600,
            tail: 200,
            ..Default::default()
        };
        let delete = request("vm delete");
        for os in [LinuxHost, Wsl] {
            delete.validate_for(os).unwrap();
        }
        assert!(delete.validate_for(MacVm).unwrap_err().message.contains("only supported for vm delete"));
        assert!(request("vm stop").validate_for(LinuxHost).unwrap_err().message.contains("only supported for vm delete"));
        let both = Request { purge: true, ..delete.clone() };
        assert!(both.validate_for(LinuxHost).unwrap_err().message.contains("--purge"));
        assert!(Request { yes: false, ..delete }.validate_for(LinuxHost).is_err());
    }

    #[test]
    fn the_help_of_linux_leads_to_a_service_and_not_to_a_vm() {
        let help = long_about(LinuxHost);
        let place = |text: &str| help.find(text).unwrap_or_else(|| panic!("no {text}: {help}"));
        assert!(place("vm schema") < place("--start --yes") && place("--start --yes") < place("vm delete"));
        assert!(!help.contains("Docker VM") && !help.contains("system uninstall"), "{help}");
        let windows = long_about(Wsl);
        assert!(windows.contains("as a service on Windows") && windows.contains("a name that a service has means the service"));
        assert!(!windows.contains("Linux") && !windows.contains("Docker VM") && !help.contains("WSL"));
        assert_eq!(long_about(MacVm), LONG_ABOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_failure_with_details_has_them_in_the_envelope() {
        let request = Request::default();
        let plain = envelope(&request, "id", Err(Failure::new("operationFailed", "no")));
        assert_eq!(plain["error"], json!({"code":"operationFailed","message":"no"}));
        let mut refused = Failure::new("admissionRefused", "refused");
        refused.details = Some(json!({"admission":"refused"}));
        let detailed = envelope(&request, "id", Err(refused.clone()));
        assert_eq!(detailed["error"]["details"], json!({"admission":"refused"}));
        // The worker sends a failure to its frontend as JSON.
        let carried: Failure = serde_json::from_value(serde_json::to_value(&refused).unwrap()).unwrap();
        assert_eq!(carried.details, refused.details);
        let carried: Failure = serde_json::from_value(json!({"code":"x","message":"y"})).unwrap();
        assert!(carried.details.is_none());
    }
    #[test]
    fn rejects_implicit_mutations_and_path_escape() {
        let mut r =
            Request::try_parse_from(["hamn", "--headless", "vm", "start", "--profile", "test"])
                .unwrap();
        assert!(r.validate().is_err());
        r.yes = true;
        assert!(r.validate().is_ok());
        r.profile = Some("../escape".into());
        assert!(r.validate().is_err());
    }
    #[test]
    fn wsl_profile_accepts_dotted_distribution_names() {
        assert!(profile_name_ok("Ubuntu-24.04", true));
        assert!(profile_name_ok("a.b_c-D9", true));
    }
    #[test]
    fn profile_rejects_dot_and_dotdot_names() {
        for allow_dot in [false, true] {
            for name in [".", "..", "", "cache", "../escape", "a/b", "a\\b", "a b"] {
                assert!(!profile_name_ok(name, allow_dot), "{name:?} allow_dot={allow_dot}");
            }
        }
    }
    #[test]
    fn macos_profile_rule_still_rejects_dotted_names() {
        assert!(!profile_name_ok("Ubuntu-24.04", false));
        assert!(profile_name_ok("Ubuntu-24_04", false));
        assert!(profile_name_ok(&"a".repeat(63), false));
        assert!(!profile_name_ok(&"a".repeat(64), false));
        assert!(!profile_name_ok(&"a".repeat(64), true));
    }
    fn rejection(arguments: &[&str]) -> String {
        let mut request = Request::try_parse_from(arguments).unwrap();
        request.normalize().unwrap();
        request.validate().unwrap_err().message
    }
    #[test]
    fn a_positional_vm_profile_is_rejected_with_the_profile_flag() {
        for arguments in [
            &["hamn", "--headless", "vm", "status", "work"][..],
            &["hamn", "--headless", "vm", "start", "work", "--yes"],
            &["hamn", "--headless", "vm", "status", "work", "extra"],
        ] {
            let message = rejection(arguments);
            assert!(
                message.starts_with("unknown operation") && message.contains("--profile <name>"),
                "{message}"
            );
        }
        // Words that follow no profile-taking VM operation keep the registry hint.
        for arguments in [
            &["hamn", "--headless", "vm", "resume"][..],
            &["hamn", "--headless", "vm", "resume", "work"],
            &["hamn", "--headless", "vm", "list", "work"],
            &["hamn", "--headless", "docker", "containers", "prune"],
        ] {
            assert_eq!(
                rejection(arguments),
                "unknown operation; use --headless capabilities"
            );
        }
    }
    #[test]
    fn a_missing_target_names_the_profile_listing() {
        for arguments in [
            &["hamn", "--headless", "vm", "status"][..],
            &["hamn", "--headless", "vm", "start", "--yes"],
            &["hamn", "--headless", "docker", "containers", "list"],
        ] {
            let message = rejection(arguments);
            assert!(
                message.contains("--profile") && message.ends_with("hamn --headless vm list"),
                "{message}"
            );
        }
        // Naming both Docker targets is not a missing profile.
        let both = rejection(&[
            "hamn",
            "--headless",
            "docker",
            "containers",
            "list",
            "--profile",
            "work",
            "--context",
            "remote",
        ]);
        assert_eq!(
            both,
            "Docker requires exactly one explicit --profile or --context"
        );
    }
    #[test]
    fn container_deletion_impact_covers_anonymous_volumes() {
        let request = Request {
            words: vec!["docker".into(), "containers".into(), "delete".into()],
            ..Default::default()
        };
        assert_eq!(
            request.impact(),
            "Delete the selected container. Its named and anonymous volumes are preserved."
        );
    }
    #[test]
    fn help_names_the_capabilities_listing() {
        use clap::CommandFactory;
        let mut command = Request::command();
        for help in [command.render_help(), command.render_long_help()] {
            let help = help.to_string();
            assert!(help.contains("hamn --headless capabilities"), "{help}");
        }
        // Someone with an image and this text alone finds the way to a service
        // before what is deleted when.
        let help = command.render_long_help().to_string();
        let place = |text: &str| help.find(text).unwrap_or_else(|| panic!("no {text}: {help}"));
        assert!(place("vm schema") < place("vm apply --profile <name> --file <file> --start") && place("--start --yes") < place("vm delete"), "{help}");
        assert!(help.contains("a stopped service refuses connections until the next vm start"), "{help}");
    }
    #[test]
    fn rosetta_takes_only_false_and_only_configures_a_profile() {
        let parse = |operation: &str, value: &str| {
            Request::try_parse_from([
                "hamn",
                "--headless",
                "vm",
                operation,
                "--profile",
                "work",
                "--yes",
                "--rosetta",
                value,
            ])
        };
        for operation in ["create", "configure"] {
            let on = parse(operation, "true").unwrap();
            assert_eq!(on.rosetta, Some(true));
            assert_eq!(
                on.validate().unwrap_err().message,
                "Rosetta support was removed; --rosetta accepts only false"
            );
            let off = parse(operation, "false").unwrap();
            assert!(off.rosetta == Some(false) && off.validate().is_ok());
            assert!(parse(operation, "maybe").is_err());
        }
        for operation in ["start", "stop", "status", "delete"] {
            let message = parse(operation, "true")
                .unwrap()
                .validate()
                .unwrap_err()
                .message;
            assert_eq!(
                message,
                "--rosetta is only supported for vm create and vm configure"
            );
        }
        let unset = Request::try_parse_from(["hamn", "--headless", "vm", "list"]).unwrap();
        assert_eq!(unset.rosetta, None);
    }
    #[test]
    fn vm_apply_takes_a_definition_file_and_a_dry_run_without_confirmation() {
        let parse = |arguments: &[&str]| {
            let mut request = Request::try_parse_from(
                [
                    &["hamn", "--headless", "vm", "apply", "--profile", "work"][..],
                    arguments,
                ]
                .concat(),
            )
            .unwrap();
            request.normalize().unwrap();
            request
        };
        let apply = parse(&["--file", "work.yaml", "--yes"]);
        assert!(apply.validate().is_ok() && apply.mutates());
        assert_eq!(apply.file.as_deref(), Some("work.yaml"));
        // A dry run changes nothing, so it is no mutation and needs no --yes.
        let dry_run = parse(&["--file", "work.yaml", "--dry-run"]);
        assert!(dry_run.dry_run && !dry_run.mutates() && dry_run.validate().is_ok());
        for (arguments, message) in [
            (&["--file", "work.yaml"][..], "mutation requires --yes"),
            (&["--yes"], "vm apply requires --file <path>"),
            (&["--dry-run"], "vm apply requires --file <path>"),
            (&["--file", "", "--yes"], "vm apply requires --file <path>"),
            (
                &["--file", "-", "--yes"],
                "vm apply reads a regular file; standard input (-) is not supported",
            ),
            (
                &["--file", "work.yaml", "--yes", "--cpu", "2"],
                "--cpu, --memory and --disk cannot be combined with vm apply; the definition file holds every setting",
            ),
            (
                &["--file", "work.yaml", "--yes", "--memory", "8"],
                "--cpu, --memory and --disk cannot be combined with vm apply; the definition file holds every setting",
            ),
            (
                &["--file", "work.yaml", "--dry-run", "--disk", "80"],
                "--cpu, --memory and --disk cannot be combined with vm apply; the definition file holds every setting",
            ),
            (
                &["--file", "work.yaml", "--yes", "--rosetta", "true"],
                "--rosetta is only supported for vm create and vm configure",
            ),
            (
                &["--file", "work.yaml", "--yes", "--watch"],
                "vm apply cannot be repeated or streamed",
            ),
            (
                &["--file", "work.yaml", "--dry-run", "--watch"],
                "vm apply cannot be repeated or streamed",
            ),
            (
                &["--file", "work.yaml", "--dry-run", "--follow"],
                "vm apply cannot be repeated or streamed",
            ),
            (&["--file", "work.yaml", "--start"], "mutation requires --yes"),
            (
                &["--file", "work.yaml", "--start", "--dry-run"],
                "--start cannot be combined with --dry-run, which starts nothing and says the same without it",
            ),
        ] {
            assert_eq!(
                parse(arguments).validate().unwrap_err().message,
                message,
                "{arguments:?}"
            );
        }
        // The profile is named by --profile, as for every VM operation, and
        // the file by --file: neither is a positional word.
        assert_eq!(
            rejection(&["hamn", "--headless", "vm", "apply", "--file", "work.yaml", "--yes"]),
            "an explicit --profile is required; list profiles with: hamn --headless vm list"
        );
        let positional = rejection(&[
            "hamn", "--headless", "vm", "apply", "work.yaml", "--profile", "work", "--yes",
        ]);
        assert!(
            positional.starts_with("unknown operation")
                && positional.contains("--file <path>")
                && positional.contains("--profile <name>"),
            "{positional}"
        );
        let started = parse(&["--file", "work.yaml", "--start", "--yes"]);
        assert!(started.start && started.mutates() && started.validate().is_ok());
        // These arguments belong to vm apply alone.
        for arguments in [
            &["hamn", "--headless", "vm", "status", "--profile", "work", "--file", "work.yaml"][..],
            &["hamn", "--headless", "vm", "start", "--profile", "work", "--yes", "--dry-run"],
            &["hamn", "--headless", "vm", "list", "--dry-run"],
            &["hamn", "--headless", "vm", "start", "--profile", "work", "--yes", "--start"],
        ] {
            assert_eq!(
                rejection(arguments),
                "--file, --dry-run and --start are only supported for vm apply"
            );
        }
    }
    #[test]
    fn vm_logs_and_vm_schema_are_reads_with_one_answer() {
        let valid = |arguments: &[&str]| {
            let request = Request::try_parse_from([&["hamn", "--headless"][..], arguments].concat()).unwrap();
            request.validate_for(crate::platform::Platform::MacVm).map(|()| request)
        };
        let logs = valid(&["vm", "logs", "--profile", "web", "--tail", "5"]).unwrap();
        assert!(!logs.mutates() && !logs.streams_logs());
        assert!(valid(&["vm", "schema"]).is_ok_and(|request| !request.mutates()));
        assert!(valid(&["vm", "logs", "--profile", "web", "--watch"]).is_ok());
        for arguments in [
            &["vm", "logs"][..],
            &["vm", "logs", "--profile", "web", "--follow"],
            &["vm", "logs", "--profile", "web", "--tail", "0"],
            &["vm", "logs", "--profile", "web", "--tail", "10001"],
            &["vm", "schema", "--follow"],
        ] {
            assert_eq!(valid(arguments).unwrap_err().code, "invalidRequest", "{arguments:?}");
        }
        for words in ["docker containers logs", "k8s pods logs"] {
            let request = Request { words: words.split(' ').map(Into::into).collect(), ..Default::default() };
            assert!(request.streams_logs(), "{words}");
        }
    }
    #[test]
    fn the_impact_on_a_service_is_told_only_for_a_known_service() {
        for operation in ["apply", "start", "stop", "delete", "reset"] {
            let mut request = Request { words: vec!["vm".into(), operation.into()], ..Default::default() };
            let docker = request.impact_on(Platform::MacVm);
            request.service = true;
            assert!(request.impact_on(Platform::MacVm) != docker && request.impact_on(Platform::MacVm).contains("service"), "{operation}");
            // The worker takes its request as before.
            assert!(!serde_json::to_string(&request).unwrap().contains("\"service\""));
        }
        let apply = Request { words: vec!["vm".into(), "apply".into()], service: true, ..Default::default() };
        assert!(apply.impact_on(Platform::MacVm).contains("every file written outside the data disk is lost"), "{}", apply.impact_on(Platform::MacVm));
        // --start is for services alone, so its text needs no known service.
        let started = Request { start: true, service: false, ..apply };
        for part in ["open connections end", "previous settings and root disk come back", "data disk stays",
            "every file written outside the data disk is lost"] {
            assert!(started.impact_on(Platform::MacVm).contains(part), "{part}: {}", started.impact_on(Platform::MacVm));
        }
        let status = Request { words: vec!["vm".into(), "status".into()], service: true, ..Default::default() };
        assert!(status.impact_on(Platform::MacVm).contains("asleep (the next connection wakes it)"), "{}", status.impact_on(Platform::MacVm));
    }
    #[test]
    fn only_vm_apply_adds_its_arguments_to_the_worker_request() {
        let serialized = |arguments: &[&str]| {
            serde_json::to_value(Request::try_parse_from(arguments).unwrap()).unwrap()
        };
        let start = serialized(&["hamn", "--headless", "vm", "start", "--profile", "work", "--yes"]);
        for member in ["file", "dry_run", "start", "built"] {
            assert!(start.get(member).is_none(), "{start}");
        }
        let apply = serialized(&[
            "hamn", "--headless", "vm", "apply", "--profile", "work", "--file", "work.yaml",
            "--dry-run",
        ]);
        assert!(apply["file"] == "work.yaml" && apply["dry_run"] == true, "{apply}");
        // The worker reads the request back with every field it was given.
        let read: Request = serde_json::from_value(apply).unwrap();
        assert!(read.dry_run && read.file.as_deref() == Some("work.yaml"));
        assert!(read.validate().is_ok());
        let built = BuiltImage { image_id: "sha256:0".into(), expected_version: String::new(), definition_version: "1".into() };
        let change = Request { start: true, built: Some(built), ..Default::default() };
        let read: Request = serde_json::from_str(&serde_json::to_string(&change).unwrap()).unwrap();
        assert!(read.start && read.built.is_some_and(|built| built.image_id == "sha256:0" && built.definition_version == "1"));
        // The image is not a person's to name.
        assert!(Request::try_parse_from(["hamn", "vm", "apply", "--built", "sha256:0"]).is_err());
    }
    #[test]
    fn purge_belongs_to_vm_delete_and_names_the_permanent_loss() {
        let parse = |arguments: &[&str]| Request::try_parse_from(arguments).unwrap();
        let purge = parse(&["hamn", "--headless", "vm", "delete", "--profile", "work", "--purge", "--yes"]);
        assert!(purge.purge && purge.mutates() && purge.validate().is_ok());
        assert!(purge.impact().contains("permanently delete the profile"), "{}", purge.impact());
        let soft = parse(&["hamn", "--headless", "vm", "delete", "--profile", "work", "--yes"]);
        assert_eq!(
            soft.impact(),
            "Stop and remove the profile from active listings. Its disk and Docker data are preserved."
        );
        assert_eq!(
            rejection(&["hamn", "--headless", "vm", "delete", "--profile", "work", "--purge"]),
            "mutation requires --yes"
        );
        assert!(
            rejection(&["hamn", "--headless", "vm", "delete", "--purge", "--yes"])
                .starts_with("an explicit --profile is required")
        );
        for arguments in [
            &["hamn", "--headless", "vm", "reset", "--profile", "work", "--purge", "--yes"][..],
            &["hamn", "--headless", "vm", "stop", "--profile", "work", "--purge", "--yes"],
            &["hamn", "--headless", "vm", "list", "--purge"],
            &[
                "hamn", "--headless", "docker", "containers", "delete", "--profile", "work",
                "--name", "web", "--purge", "--yes",
            ],
        ] {
            assert_eq!(
                rejection(arguments),
                "--purge is only supported for vm delete and vm down",
                "{arguments:?}"
            );
        }
        let soft = serde_json::to_value(&soft).unwrap();
        assert!(soft.get("purge").is_none(), "{soft}");
        let purge = serde_json::to_value(&purge).unwrap();
        assert_eq!(purge["purge"], true, "{purge}");
        let read: Request = serde_json::from_value(purge).unwrap();
        assert!(read.purge && read.validate().is_ok());
    }
    #[test]
    fn vm_up_and_down_select_the_vm_by_an_absolute_workspace() {
        let parse = |arguments: &[&str]| {
            let mut request = Request::try_parse_from(
                [&["hamn", "--headless", "vm"][..], arguments].concat(),
            )
            .unwrap();
            request.normalize().unwrap();
            request
        };
        let up = parse(&["up", "--workspace", "/work/tree", "--yes", "--memory", "2"]);
        assert!(up.validate().is_ok() && up.mutates() && up.selects_workspace());
        assert!(up.impact().contains("its git directory read-only"), "{}", up.impact());
        let up = parse(&["up", "--workspace", "/work/tree", "--yes", "--no-git-mount"]);
        assert!(up.validate().is_ok() && !up.impact().contains("git"), "{}", up.impact());
        let down = parse(&["down", "--workspace", "/work/tree", "--yes"]);
        assert!(down.validate().is_ok() && down.impact().contains("preserved"));
        let purge = parse(&["down", "--workspace", "/work/tree", "--purge", "--yes"]);
        assert!(purge.validate().is_ok() && purge.impact().contains("permanently delete"));
        // vm list reclaims gone workspaces without --yes, and says so.
        let list = parse(&["list"]);
        assert!(list.validate().is_ok() && !list.mutates());
        assert!(list.impact().contains("whose workspace path no longer exists and whose VM is stopped is permanently deleted"), "{}", list.impact());
        assert_eq!(
            purge.target(),
            json!({"profile":null, "workspace":"/work/tree", "context":null,
                "namespace":null, "name":null, "dockerConfig":null})
        );
        for (arguments, message) in [
            (&["up", "--workspace", "/work/tree"][..], "mutation requires --yes"),
            (&["up", "--yes"], "vm up and vm down require --workspace <absolute path>"),
            (&["down", "--purge", "--yes"], "vm up and vm down require --workspace <absolute path>"),
            (&["up", "--workspace", "work/tree", "--yes"], "--workspace must be an absolute path"),
            (&["down", "--workspace", "", "--yes"], "--workspace must be an absolute path"),
            (&["up", "--workspace", "/w\0x", "--yes"], "--workspace must be an absolute path"),
            (
                &["up", "--workspace", "/work/tree", "--profile", "work", "--yes"],
                "vm up and vm down select the VM with --workspace, not --profile",
            ),
            (
                &["start", "--workspace", "/work/tree", "--profile", "work", "--yes"],
                "--workspace is only supported for vm up, vm down and vm access",
            ),
            (
                &["down", "--workspace", "/work/tree", "--no-git-mount", "--yes"],
                "--no-git-mount is only supported for vm up",
            ),
            (
                &["up", "/work/tree", "--yes"],
                "unknown operation; pass the workspace with --workspace <absolute path>, not a positional word",
            ),
        ] {
            assert_eq!(parse(arguments).validate().unwrap_err().message, message, "{arguments:?}");
        }
        // Both arguments reach the worker only when set.
        let start = serde_json::to_value(parse(&["start", "--profile", "work", "--yes"])).unwrap();
        assert!(start.get("workspace").is_none() && start.get("no_git_mount").is_none(), "{start}");
        let sent = serde_json::to_value(parse(&["up", "--workspace", "/w", "--no-git-mount", "--yes"])).unwrap();
        assert!(sent["workspace"] == "/w" && sent["no_git_mount"] == true, "{sent}");
        let read: Request = serde_json::from_value(sent).unwrap();
        assert!(read.no_git_mount && read.validate().is_ok());
    }
    #[test]
    fn failures_never_publish_success_data() {
        let result = envelope(
            &Request::default(),
            "test",
            Err(Failure::new("conflict", "busy")),
        );
        assert_eq!(result["ok"], false);
        assert!(result["data"].is_null());
    }
}

/// Read-only help selection. Parse all other flags normally so option values
/// named "system" or "upgrade" cannot accidentally select operation help.
pub fn upgrade_help(args: &[std::ffi::OsString]) -> Option<&'static str> {
    if !args.iter().any(|arg| arg == "--help" || arg == "-h") {
        return None;
    }
    let request =
        Request::try_parse_from(args.iter().filter(|arg| *arg != "--help" && *arg != "-h")).ok()?;
    if !matches!(
        request.operation().as_str(),
        "system upgrade"
    ) {
        return None;
    }
    Some(
        "Upgrade Hamn to the latest stable release.\n\nUsage: hamn --headless system upgrade [--check | --yes [--force]] [--manifest URL]\n\nOptions:\n  --check           Read metadata only; no installation or recovery\n  --force           Reinstall the same host release; never downgrade\n  --yes             Required for installation, not --check\n  --manifest URL    Select a release manifest instead of latest stable\n  --timeout SECONDS Operation deadline, 1..3600 (default: 600)\n  -h, --help        Show this help without downloading or installing\n\nProgress is written to stderr; stdout contains the JSON result.\nThe host archive and guest image are verified before installation.\nExisting VMs are not restarted; the selected image is for new profile disks.\n\nRecovery: retry the same command with all original options (including --manifest) to recover an interrupted transaction.\nFor incompatible older installers, see https://github.com/Palbahngmiyine/Hamn#install\n",
    )
}

#[cfg(test)]
mod upgrade_help_tests {
    use super::*;
    #[test]
    fn docker_context_limits_do_not_narrow_existing_kubernetes_contexts() {
        let parse = |domain: &str, context: &str| {
            Request::try_parse_from([
                "hamn",
                "--headless",
                domain,
                if domain == "docker" {
                    "containers"
                } else {
                    "pods"
                },
                "list",
                "--context",
                context,
            ])
            .unwrap()
        };
        assert!(parse("k8s", &"x".repeat(254)).validate().is_ok());
        assert!(parse("docker", &"가".repeat(253)).validate().is_ok());
        for value in [String::new(), "x".repeat(254), "line\nbreak".into()] {
            assert!(parse("docker", &value).validate().is_err());
        }
    }
    fn help(args: &[&str]) -> Option<&'static str> {
        upgrade_help(
            &args
                .iter()
                .map(std::ffi::OsString::from)
                .collect::<Vec<_>>(),
        )
    }
    #[test]
    fn upgrade_help_handles_option_order_without_mutation_confirmation() {
        for args in [
            vec!["hamn", "--headless", "system", "upgrade", "--help"],
            vec![
                "hamn",
                "system",
                "upgrade",
                "-h",
                "--manifest",
                "https://example.test/release",
            ],
        ] {
            let text = help(&args).unwrap();
            assert!(text.contains("--yes"));
            assert!(text.contains("stderr"));
            assert!(text.contains("Existing VMs are not restarted"));
        }
    }
    #[test]
    fn unrelated_or_invalid_arguments_keep_normal_parser_help() {
        for args in [
            vec!["hamn", "--help"],
            vec!["hamn", "system", "upgrade"],
            vec!["hamn", "--profile", "system", "upgrade", "--help"],
            vec!["hamn", "system", "upgrade", "--unknown", "--help"],
            vec!["hamn", "system", "update", "--help"],
            vec!["hamn", "system", "uninstall", "--help"],
        ] {
            assert!(help(&args).is_none());
        }
    }
}
