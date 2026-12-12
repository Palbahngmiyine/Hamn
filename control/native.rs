use crate::{
    model::{Failure, Result},
    preferences::Workspace,
    tui_state::{State, split_command},
};
use serde_json::Value;
use std::{ffi::OsStr, path::PathBuf};
use tokio::io::AsyncReadExt;

// Connection and authentication options must survive both command parsing and
// selection-derived actions. Keep one vocabulary for those two boundaries.
pub(crate) const KUBE_CONNECTION_VALUES: &[&str] = &[
    "--context",
    "--kubeconfig",
    "--namespace",
    "-n",
    "--cluster",
    "--user",
    "--server",
    "-s",
    "--token",
    "--certificate-authority",
    "--client-certificate",
    "--client-key",
    "--request-timeout",
    "--as",
    "--as-group",
    "--as-uid",
    "--as-user-extra",
    "--cache-dir",
    "--tls-server-name",
    "--username",
    "--password",
    "--proxy-url",
    "--kuberc",
];
pub(crate) const KUBE_CONNECTION_FLAGS: &[&str] = &[
    "--insecure-skip-tls-verify",
    "--disable-compression",
    "--warnings-as-errors",
    "--match-server-version",
];
/// Docker words that `parse` replaces with the command that lists them.
pub(crate) const DOCKER_VIEW_ALIASES: &[(&str, &[&str])] = &[
    ("containers", &["ps"]),
    ("volumes", &["volume", "ls"]),
    ("networks", &["network", "ls"]),
];
/// kubectl resource words that `parse` reads as `get <word>`, unless an
/// installed plugin owns the word.
pub(crate) const KUBE_VIEW_ALIASES: &[&str] = &[
    "pods",
    "po",
    "deployments",
    "deploy",
    "services",
    "svc",
    "nodes",
    "namespaces",
    "ns",
    "statefulsets",
    "sts",
    "daemonsets",
    "ds",
    "jobs",
    "cronjobs",
    "ingresses",
    "pvcs",
];

#[derive(Clone, Debug)]
pub struct Invocation {
    pub workspace: Workspace,
    pub args: Vec<String>,
    pub target: String,
    pub resource: Option<String>,
    pub hamn_profile: Option<String>,
    pub reset_selection: bool,
    pub body: Option<Vec<u8>>,
}
impl Invocation {
    pub fn program(&self) -> &'static str {
        if self.workspace == Workspace::Containers {
            "docker"
        } else {
            "kubectl"
        }
    }
    pub fn command(&self, structured: bool) -> tokio::process::Command {
        let mut command = tokio::process::Command::new(self.program());
        command.args(&self.args);
        if structured && self.resource.is_some() {
            if self.workspace == Workspace::Containers {
                command.args([
                    "--format",
                    if self.resource.as_deref() == Some("projects") {
                        "json"
                    } else {
                        "{{json .}}"
                    },
                ]);
                if matches!(
                    self.resource.as_deref(),
                    Some("containers" | "images" | "networks")
                ) {
                    command.arg("--no-trunc");
                }
            } else {
                command.args(["-o", "json"]);
            }
        }
        command
    }
}
fn has(args: &[String], names: &[&str], workspace: Workspace) -> bool {
    crate::native_flags::options(args, workspace)
        .iter()
        .any(|s| {
            names.iter().any(|n| {
                s == n
                    || s.starts_with(&format!("{n}="))
                    || (n.len() == 2 && s.starts_with(n) && s.len() > 2)
            })
        })
}
fn kube_all_namespaces(inspected: &[String]) -> bool {
    let root = crate::native_flags::command(inspected, Workspace::Kubernetes);
    let mut enabled = false;
    let mut args = inspected.iter();
    while let Some(arg) = args.next() {
        if arg == "--" {
            break;
        }
        if crate::native_flags::takes_value_in(arg, Workspace::Kubernetes, root) {
            args.next();
            continue;
        }
        if ["--all-namespaces", "-A"].contains(&arg.as_str()) {
            enabled = true;
        } else if let Some(value) = arg
            .strip_prefix("--all-namespaces=")
            .or_else(|| arg.strip_prefix("-A="))
        {
            enabled = docker_bool(value);
        }
    }
    enabled
}
pub(crate) fn command_index(args: &[String], workspace: Workspace) -> Option<usize> {
    let values = if workspace == Workspace::Containers {
        crate::native_flags::DOCKER_VALUES
    } else {
        KUBE_CONNECTION_VALUES
    };
    let mut i = 0;
    while i < args.len() {
        let word = &args[i];
        if !word.starts_with('-') {
            return Some(i);
        }
        if values.contains(&word.as_str())
            || (workspace == Workspace::Kubernetes
                && crate::native_flags::KUBE_GLOBAL_VALUES.contains(&word.as_str()))
        {
            i += 2;
        } else if word.contains('=')
            || values
                .iter()
                .any(|n| n.len() == 2 && word.starts_with(n) && word.len() > 2)
            || ["--debug", "-D", "--tls", "--tlsverify"].contains(&word.as_str())
            || KUBE_CONNECTION_FLAGS.contains(&word.as_str())
        {
            i += 1;
        } else if let Some(parts) = crate::native_flags::short_group(word, workspace) {
            i += if parts
                .last()
                .is_some_and(|last| crate::native_flags::takes_value(last, workspace))
            {
                2
            } else {
                1
            };
        } else {
            return None;
        }
    }
    None
}
fn resource(args: &[String], workspace: Workspace) -> Option<String> {
    if has(args, &["--help", "-h"], workspace)
        || crate::native_flags::options(args, workspace)
            .iter()
            .any(|s| s == "--")
    {
        return None;
    }
    let i = command_index(args, workspace)?;
    let words: Vec<_> = args[i..].iter().map(String::as_str).collect();
    if workspace == Workspace::Containers {
        if has(
            &args[i..],
            &[
                "--format",
                "--quiet",
                "-q",
                "--digests",
                "--no-trunc",
                "--tree",
            ],
            workspace,
        ) {
            return None;
        }
        match words.as_slice() {
            ["ps", ..] | ["container", "ls" | "ps" | "list", ..] => Some("containers".into()),
            ["images", ..] | ["image", "ls" | "list", ..] => Some("images".into()),
            ["compose", "ls" | "list", ..] => Some("projects".into()),
            ["volume", "ls" | "list", ..] => Some("volumes".into()),
            ["network", "ls" | "list", ..] => Some("networks".into()),
            _ => None,
        }
    } else {
        if has(
            args,
            &[
                "--output",
                "-o",
                "--watch",
                "-w",
                "--watch-only",
                "--raw",
                "--output-watch-events",
                "--no-headers",
                "--show-labels",
                "--label-columns",
                "-L",
                "--show-kind",
            ],
            workspace,
        ) || kube_short_output(args)
        {
            return None;
        }
        match words.as_slice() {
            ["get", resource, ..]
                if !resource.is_empty()
                    && resource
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b".-".contains(&c))
                    && !resource.starts_with('-') =>
            {
                Some((*resource).into())
            }
            _ => None,
        }
    }
}
// pflag consumes the rest of a short-option group as soon as a value option is
// encountered. Only classify display options here; kubectl still parses argv.
fn kube_short_output(args: &[String]) -> bool {
    let mut skip_value = false;
    for arg in args {
        if skip_value {
            skip_value = false;
            continue;
        }
        if arg == "--" {
            break;
        }
        if KUBE_CONNECTION_VALUES.contains(&arg.as_str())
            || [
                "--selector",
                "--field-selector",
                "--filename",
                "--kustomize",
                "--sort-by",
                "--template",
                "--chunk-size",
                "--subresource",
                "--v",
                "--vmodule",
                "--profile",
                "--profile-output",
            ]
            .contains(&arg.as_str())
        {
            skip_value = true;
        } else if arg.starts_with('-') && !arg.starts_with("--") {
            for (offset, flag) in arg[1..].char_indices() {
                let rest = &arg[offset + 1 + flag.len_utf8()..];
                if ['o', 'w', 'L', 'h'].contains(&flag) {
                    return true;
                }
                if ['n', 's', 'l', 'f', 'k', 'v'].contains(&flag) {
                    skip_value = rest.is_empty();
                    break;
                }
                if rest.starts_with('=') {
                    break;
                }
                // Unknown option groups are passed through without injecting
                // output flags whose interaction cannot be established here.
                if flag != 'A' {
                    return true;
                }
            }
        }
    }
    false
}
/// Whether a PATH lookup of command `name` in `directory` finds a program:
/// a file `name` with any execute bit on Unix.
#[cfg(unix)]
pub(crate) fn runnable_in(directory: &std::path::Path, name: &str, _: Lookup) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(directory.join(name))
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
/// Windows has no execute bit: a file named as `lookup` would try. Go's
/// and Rust's searches skip an empty PATH entry instead of reading the
/// current directory; `windows_search_finds` skips it for both lookups. Go's
/// separate current-directory step is in `go_lookpath_directories`.
#[cfg(not(unix))]
pub(crate) fn runnable_in(directory: &std::path::Path, name: &str, lookup: Lookup) -> bool {
    let names = match lookup {
        Lookup::RustSpawn => rust_spawn_names(name),
        Lookup::GoLookPath => go_lookpath_names(name, std::env::var("PATHEXT").ok().as_deref()),
    };
    windows_search_finds(&[directory.to_path_buf()], &names, lookup)
}
/// The Windows search of `lookup` for `names` over `directories`, in order.
/// Empty directories are skipped. A file or a link to one is a program.
/// Go's search passes over anything else. Rust's std stops at the first
/// entry that exists under the name, link not followed
/// (`std/src/sys/process/windows.rs` `program_exists`), so a directory or a
/// broken link there hides a program in a later directory.
#[cfg_attr(unix, allow(dead_code))]
fn windows_search_finds(directories: &[PathBuf], names: &[String], lookup: Lookup) -> bool {
    let is_file = |path: &PathBuf| std::fs::metadata(path).is_ok_and(|m| m.is_file());
    let mut candidates = directories
        .iter()
        .filter(|directory| !directory.as_os_str().is_empty())
        .flat_map(|directory| names.iter().map(|name| directory.join(name)));
    match lookup {
        Lookup::RustSpawn => rust_spawn_path_in(directories, names).is_some(),
        Lookup::GoLookPath => candidates.any(|path| is_file(&path)),
    }
}
/// Rust's std search over `directories` for `names`: the first entry that
/// exists under a name, link not followed, decides; it is the program only
/// when it is a file or a link to one. Empty directories are skipped.
#[cfg_attr(unix, allow(dead_code))]
fn rust_spawn_path_in(directories: &[PathBuf], names: &[String]) -> Option<PathBuf> {
    directories
        .iter()
        .filter(|directory| !directory.as_os_str().is_empty())
        .flat_map(|directory| names.iter().map(|name| directory.join(name)))
        .find(|path| std::fs::symlink_metadata(path).is_ok())
        .filter(|path| std::fs::metadata(path).is_ok_and(|m| m.is_file()))
}
/// The directories kubectl's plugin search (Go's `exec.LookPath`) tries.
/// On Windows Go first tries the current directory unless the variable
/// `NoDefaultCurrentDirectoryInExePath` exists (Go 1.27
/// `os/exec/lp_windows.go`), and kubectl accepts that match (`exec.ErrDot`,
/// `kubectl/pkg/cmd/skiplookerr_go119.go`). On Unix an empty PATH entry is
/// the current directory instead.
fn go_lookpath_directories(path: Option<&OsStr>, current_directory_first: bool) -> Vec<PathBuf> {
    current_directory_first
        .then(|| PathBuf::from("."))
        .into_iter()
        .chain(path.into_iter().flat_map(std::env::split_paths))
        .collect()
}
/// The directories Hamn's own `Command::new` searches: PATH on Unix. On
/// Windows Rust's std (`std/src/sys/process/windows.rs` `search_paths`)
/// first tries Hamn's directory, the system directory and the Windows
/// directory; its other step, a child PATH, Hamn never sets.
fn rust_spawn_directories(
    application: Option<PathBuf>,
    system: [Option<PathBuf>; 2],
    path: Option<&OsStr>,
) -> Vec<PathBuf> {
    application
        .into_iter()
        .chain(system.into_iter().flatten())
        .chain(path.into_iter().flat_map(std::env::split_paths))
        .collect()
}
/// The program Hamn's `Command::new(name)` would run: on Unix the first PATH
/// directory's executable file `name`; on Windows the RustSpawn rule of
/// [`rust_spawn_path_in`] over std's directories. `None` when nothing is
/// found. The path is absolute when the searched directories are.
pub(crate) fn rust_spawn_path(name: &str) -> Option<PathBuf> {
    #[cfg(unix)]
    let (application, system) = (None, [None, None]);
    #[cfg(not(unix))]
    let (application, system) = (
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(PathBuf::from)),
        windows_directories(),
    );
    let directories =
        rust_spawn_directories(application, system, std::env::var_os("PATH").as_deref());
    // Unix `execvp` passes over what it cannot run; Windows does not, so
    // its search is judged as a whole rather than one directory at a time.
    #[cfg(unix)]
    return directories
        .iter()
        .find(|directory| runnable_in(directory, name, Lookup::RustSpawn))
        .map(|directory| directory.join(name));
    #[cfg(not(unix))]
    rust_spawn_path_in(&directories, &rust_spawn_names(name))
}
/// Whether Hamn's `Command::new(name)` would find a program.
pub(crate) fn spawn_finds(name: &str) -> bool {
    rust_spawn_path(name).is_some()
}
/// `GetSystemDirectoryW` and `GetWindowsDirectoryW`, read as std reads them.
#[cfg(not(unix))]
fn windows_directories() -> [Option<PathBuf>; 2] {
    use std::os::windows::ffi::OsStringExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemDirectoryW(buffer: *mut u16, size: u32) -> u32;
        fn GetWindowsDirectoryW(buffer: *mut u16, size: u32) -> u32;
    }
    let read = |call: unsafe extern "system" fn(*mut u16, u32) -> u32| {
        // 32767 UTF-16 units is the longest Windows path, plus the NUL.
        let mut buffer = vec![0u16; 32768];
        // SAFETY: the call writes at most `buffer.len()` units into it.
        let length = unsafe { call(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        // 0 is a failure; a length not below the size is the size needed.
        (length != 0 && length < buffer.len())
            .then(|| PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length])))
    };
    [read(GetSystemDirectoryW), read(GetWindowsDirectoryW)]
}
/// Which program will search PATH for the name. Unix search is the same for
/// both; on Windows they add different extensions.
#[derive(Clone, Copy)]
pub(crate) enum Lookup {
    /// Hamn's own `Command::new`: `.exe` is added to a name without one.
    #[cfg_attr(
        not(unix),
        allow(dead_code, reason = "Windows searches through rust_spawn_path_in")
    )]
    RustSpawn,
    /// kubectl's plugin search, Go's `exec.LookPath`: PATHEXT.
    GoLookPath,
}
#[cfg_attr(unix, allow(dead_code))]
fn has_extension(name: &str) -> bool {
    std::path::Path::new(name).extension().is_some()
}
#[cfg_attr(unix, allow(dead_code))]
fn rust_spawn_names(name: &str) -> Vec<String> {
    vec![if has_extension(name) {
        name.into()
    } else {
        format!("{name}.exe")
    }]
}
/// The names Go's `exec.LookPath` tries on Windows: a name that has an
/// extension as it is first, then the name plus each PATHEXT extension
/// (`;`-separated, a missing leading dot added). An unset or empty PATHEXT
/// means `.com;.exe;.bat;.cmd`; one with no extensions means the bare name.
#[cfg_attr(unix, allow(dead_code))]
fn go_lookpath_names(name: &str, pathext: Option<&str>) -> Vec<String> {
    let extensions: Vec<String> = match pathext.filter(|value| !value.is_empty()) {
        None => [".com", ".exe", ".bat", ".cmd"].map(String::from).to_vec(),
        Some(value) => value
            .split(';')
            .filter(|extension| !extension.is_empty())
            .map(|extension| {
                let extension = extension.to_lowercase();
                if extension.starts_with('.') {
                    extension
                } else {
                    format!(".{extension}")
                }
            })
            .collect(),
    };
    if extensions.is_empty() {
        return vec![name.into()];
    }
    let bare = has_extension(name).then(|| name.to_string());
    bare.into_iter()
        .chain(
            extensions
                .iter()
                .map(|extension| format!("{name}{extension}")),
        )
        .collect()
}
pub(crate) fn installed_kubectl_plugin(args: &[String], index: Option<usize>) -> bool {
    let Some(index) = index else {
        return false;
    };
    let create_extension = args[index] == "create"
        && args.get(index + 1).is_some_and(|name| {
            !name.starts_with('-')
                && ![
                    "clusterrole",
                    "clusterrolebinding",
                    "configmap",
                    "cm",
                    "cronjob",
                    "cj",
                    "deployment",
                    "deploy",
                    "ingress",
                    "ing",
                    "job",
                    "namespace",
                    "ns",
                    "poddisruptionbudget",
                    "pdb",
                    "priorityclass",
                    "pc",
                    "quota",
                    "resourcequota",
                    "role",
                    "rolebinding",
                    "secret",
                    "service",
                    "svc",
                    "serviceaccount",
                    "sa",
                    "token",
                ]
                .contains(&name.as_str())
        });
    // These are kubectl's built-in command roots, not an implementation of their flags.
    if !create_extension
        && [
            "annotate",
            "api-resources",
            "api-versions",
            "apply",
            "attach",
            "auth",
            "autoscale",
            "certificate",
            "cluster-info",
            "completion",
            "config",
            "cordon",
            "cp",
            "create",
            "debug",
            "delete",
            "describe",
            "diff",
            "drain",
            "edit",
            "events",
            "exec",
            "explain",
            "expose",
            "get",
            "help",
            "kuberc",
            "kustomize",
            "label",
            "logs",
            "options",
            "patch",
            "plugin",
            "port-forward",
            "proxy",
            "replace",
            "rollout",
            "run",
            "scale",
            "set",
            "taint",
            "top",
            "uncordon",
            "version",
            "wait",
        ]
        .contains(&args[index].as_str())
    {
        return false;
    }
    let directories = go_lookpath_directories(
        std::env::var_os("PATH").as_deref(),
        cfg!(not(unix)) && std::env::var_os("NoDefaultCurrentDirectoryInExePath").is_none(),
    );
    plugin_on_path(&directories, &args[index..], create_extension)
}
/// Whether `directories` hold a plugin kubectl would run for `words`, the
/// command line from the command root on.
fn plugin_on_path(directories: &[PathBuf], words: &[String], create_extension: bool) -> bool {
    let mut candidate = String::from("kubectl");
    for part in words {
        if part.starts_with('-') || part.contains('/') {
            break;
        }
        candidate.push('-');
        candidate.push_str(&part.replace('-', "_"));
        // create is the only built-in root that permits new plugin subcommands.
        // A kubectl-create executable cannot replace the built-in root itself.
        if create_extension && candidate == "kubectl-create" {
            continue;
        }
        // kubectl looks up only this name, each word's `-` written as `_`
        // (kubectl `pkg/cmd/plugin.go` `HandlePluginCommand`).
        if directories
            .iter()
            .any(|dir| runnable_in(dir, &candidate, Lookup::GoLookPath))
        {
            return true;
        }
    }
    false
}
pub fn command_workspace(text: &str, fallback: Workspace) -> Workspace {
    match split_command(text)
        .ok()
        .and_then(|words| words.first().cloned())
        .as_deref()
    {
        Some("docker" | "vm") => Workspace::Containers,
        Some("kubectl" | "k8s" | "contexts" | "ctx") => Workspace::Kubernetes,
        _ => fallback,
    }
}
pub fn parse(text: &str, state: &State) -> Result<Invocation> {
    parse_for(text, state, crate::platform::CURRENT, std::env::var_os("DOCKER_HOST").as_deref())
}

fn parse_for(
    text: &str,
    state: &State,
    platform: crate::platform::Platform,
    docker_host: Option<&std::ffi::OsStr>,
) -> Result<Invocation> {
    let mut args = split_command(text)?;
    let explicit_program = args
        .first()
        .is_some_and(|s| s == "docker" || s == "kubectl");
    let workspace = match args.first().map(String::as_str) {
        Some("docker") => {
            args.remove(0);
            Workspace::Containers
        }
        Some("kubectl") => {
            args.remove(0);
            Workspace::Kubernetes
        }
        _ => state.workspace,
    };
    if args.is_empty() && !explicit_program {
        args.push(
            if workspace == Workspace::Containers {
                "ps"
            } else {
                "get"
            }
            .into(),
        );
        if workspace == Workspace::Kubernetes {
            args.push("pods".into());
        }
    }
    // Installed plugins own their original argv before convenience aliases are
    // considered; an alias must never turn a plugin into a different operation.
    let plugin = workspace == Workspace::Kubernetes
        && installed_kubectl_plugin(&args, command_index(&args, workspace));
    let first = args.first().map(String::as_str).unwrap_or("");
    if workspace == Workspace::Containers {
        if let Some((_, command)) = DOCKER_VIEW_ALIASES
            .iter()
            .find(|(alias, _)| *alias == first)
        {
            args.splice(0..1, command.iter().map(|word| word.to_string()))
                .for_each(drop);
        }
    } else if !plugin && KUBE_VIEW_ALIASES.contains(&first) {
        args.insert(0, "get".into());
    }
    let index = command_index(&args, workspace);
    let inspected = crate::native_flags::inspect(&args, workspace);
    let all_namespaces = workspace == Workspace::Kubernetes && kube_all_namespaces(&inspected);
    let inspected_index = command_index(&inspected, workspace);
    let config_command = index.is_some_and(|i| {
        args[i]
            == if workspace == Workspace::Containers {
                "context"
            } else {
                "config"
            }
    });
    let explicit = if workspace == Workspace::Containers {
        has(
            &inspected[..inspected_index.unwrap_or(inspected.len())],
            &["--context", "-c", "--host", "-H", "--config"],
            workspace,
        )
    } else {
        has(&inspected, &["--context", "--kubeconfig"], workspace)
    };
    let mut defaults = Vec::new();
    let mut hamn_profile = None;
    if !config_command && !explicit && !plugin {
        if workspace == Workspace::Containers {
            if let Some(context) = &state.docker_context {
                defaults.extend(["--context".into(), context.clone()]);
            } else if platform != crate::platform::Platform::MacVm {
                defaults.extend(["--host".into(), crate::platform::host_endpoint(platform, docker_host)?]);
            } else {
                let home =
                    std::env::var("HOME").map_err(|e| Failure::new("configurationInvalid", e))?;
                hamn_profile = Some(
                    state
                        .request
                        .profile
                        .clone()
                        .unwrap_or_else(|| "default".into()),
                );
                defaults.extend([
                    "--host".into(),
                    format!(
                        "unix://{home}/.hamn/{}/docker.sock",
                        state.request.profile.as_deref().unwrap_or("default")
                    ),
                ]);
            }
        } else {
            if let Some(context) = &state.request.context {
                defaults.extend(["--context".into(), context.clone()]);
            }
            if !has(&inspected, &["--namespace", "-n"], workspace) && !all_namespaces {
                if let Some(namespace) = &state.request.namespace {
                    defaults.extend(["--namespace".into(), namespace.clone()]);
                }
            }
        }
    }
    if workspace == Workspace::Kubernetes && !plugin && !has(&args, &["--kubeconfig"], workspace) {
        if let Some(config) = &state.request.kubeconfig {
            defaults.extend(["--kubeconfig".into(), config.clone()]);
        }
    }
    if workspace == Workspace::Containers
        && !config_command
        && !has(
            &args[..index.unwrap_or(args.len())],
            &["--config"],
            workspace,
        )
    {
        if let Some(config) = &state.docker_config {
            defaults.splice(0..0, ["--config".into(), config.clone()]);
        }
    }
    defaults.extend(args);
    let resource = resource(&defaults, workspace);
    // Display all connection/scope arguments exactly; credentials are never included in the header.
    let mut target = Vec::new();
    let connections = crate::native_actions::connections(&defaults, workspace, None);
    let mut skip_value = false;
    for (i, arg) in connections.iter().enumerate() {
        if skip_value {
            skip_value = false;
            continue;
        }
        for name in [
            "--context",
            "-c",
            "--host",
            "-H",
            "--config",
            "--namespace",
            "-n",
            "--kubeconfig",
            "--cluster",
            "--server",
            "-s",
            "--tls-server-name",
        ] {
            if arg == name {
                target.push(format!(
                    "{name} {}",
                    connections.get(i + 1).map(String::as_str).unwrap_or("")
                ));
            } else if arg.starts_with(&format!("{name}="))
                || (name.len() == 2 && arg.starts_with(name) && arg.len() > 2)
            {
                target.push(arg.clone());
            }
        }
        skip_value = crate::native_flags::takes_value(arg, workspace);
    }
    if all_namespaces {
        target.push("all namespaces".into());
    }
    Ok(Invocation {
        workspace,
        hamn_profile,
        body: None,
        args: defaults,
        target: if plugin {
            format!(
                "Plugin-defined target / inherited CLI configuration {}",
                target.join("  ")
            )
        } else if target.is_empty() {
            "CLI environment / configuration".into()
        } else {
            target.join("  ")
        },
        resource,
        reset_selection: config_command,
    })
}
fn docker_list_bool(invocation: &Invocation, name: &str, short: char) -> (bool, Option<usize>) {
    // Docker/pflag accepts grouped short flags and repeated booleans (last wins).
    // Preserve the original flags and append one explicit override, rather than
    // deleting tokens that may also contain size/latest flags or filter values.
    let mut showing_all = false;
    let mut skip_value = false;
    let mut override_at = None;
    let index =
        command_index(&invocation.args, invocation.workspace).unwrap_or(invocation.args.len());
    for (position, arg) in invocation.args.iter().enumerate().skip(index) {
        if skip_value {
            skip_value = false;
            continue;
        }
        if arg == "--" {
            break;
        }
        if arg == name {
            showing_all = true;
        } else if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
            showing_all = docker_bool(value);
            override_at = Some(position);
        } else if [
            "--filter",
            "--last",
            "--format",
            "--context",
            "--host",
            "--config",
            "--log-level",
            "--tlscacert",
            "--tlscert",
            "--tlskey",
        ]
        .contains(&arg.as_str())
        {
            skip_value = true;
        } else if arg.starts_with('-') && !arg.starts_with("--") {
            for (offset, flag) in arg[1..].char_indices() {
                let rest = &arg[offset + 1 + flag.len_utf8()..];
                if ['f', 'n', 'c', 'H'].contains(&flag) {
                    skip_value = rest.is_empty();
                    break;
                }
                if flag == short {
                    showing_all = rest.strip_prefix('=').map(docker_bool).unwrap_or(true);
                }
                if rest.starts_with('=') {
                    break;
                }
                // Unknown shorthands remain the CLI's responsibility, including
                // their value consumption. Never interpret their suffix as -a.
                if !['a', 's', 'l', 'q', 'D'].contains(&flag) {
                    break;
                }
            }
        }
    }
    (showing_all, override_at)
}
pub fn show_size(invocation: &Invocation) -> bool {
    docker_list_bool(invocation, "--size", 's').0
}
pub fn toggle_all(invocation: &mut Invocation) {
    let (showing_all, override_at) = docker_list_bool(invocation, "--all", 'a');
    let value = format!("--all={}", !showing_all);
    if override_at.is_some_and(|position| position + 1 == invocation.args.len()) {
        *invocation.args.last_mut().unwrap() = value;
    } else {
        invocation.args.push(value);
    }
}
fn docker_bool(value: &str) -> bool {
    ["1", "t", "T", "true", "TRUE", "True"].contains(&value)
}

/// The failure code of a Docker CLI that exited because it could not reach
/// its daemon. Other nonzero exits keep `cliError`.
pub const DOCKER_UNREACHABLE: &str = "dockerUnreachable";

// The Docker CLI reports an unreachable daemon only as text. These are its
// client's connection messages, current and earlier releases. "error during
// connect" also covers a socket that accepts and then closes the connection,
// which is how a forward behaves while nothing listens behind it. Usage
// errors, unknown commands and permission errors contain none of them.
const DOCKER_UNREACHABLE_MESSAGES: &[&str] = &[
    "failed to connect to the docker API at",
    "Cannot connect to the Docker daemon",
    "error during connect:",
    "the docker daemon is not running",
];

fn docker_unreachable(stderr: &str) -> bool {
    DOCKER_UNREACHABLE_MESSAGES
        .iter()
        .any(|message| stderr.contains(message))
}
pub async fn query(invocation: &Invocation) -> Result<Value> {
    let (mut child, stdout, stderr) =
        crate::query_process::QueryProcess::spawn(invocation.command(true)).map_err(|e| {
            Failure::new("cliUnavailable", format!("{}: {e}", invocation.program()))
        })?;
    async fn read(reader: impl tokio::io::AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        reader
            .take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err(std::io::Error::other(
                "CLI output exceeds 16 MiB; / filters fetched rows only. Narrow with --namespace, --selector or --field-selector.",
            ));
        }
        Ok(bytes)
    }
    let (status, out, err) = tokio::try_join!(child.wait(), read(stdout), read(stderr))
        .map_err(|e| Failure::new("cliError", e))?;
    if !status.success() {
        let err = String::from_utf8_lossy(&err);
        let daemon_unreachable =
            invocation.workspace == Workspace::Containers && docker_unreachable(&err);
        return Err(Failure::new(
            if daemon_unreachable {
                DOCKER_UNREACHABLE
            } else {
                "cliError"
            },
            format!("{} exited {}: {}", invocation.program(), status, err),
        ));
    }
    if out.len() > 16 * 1024 * 1024 {
        return Err(Failure::new(
            "responseTooLarge",
            "CLI output exceeds 16 MiB; / filters fetched rows only. Narrow with --namespace, --selector or --field-selector.",
        ));
    }
    if invocation.workspace == Workspace::Containers {
        let rows: std::result::Result<Vec<Value>, _> = out
            .split(|b| *b == b'\n')
            .filter(|line| !line.is_empty())
            .map(serde_json::from_slice)
            .collect();
        let rows = rows.map_err(|e| Failure::new("cliProtocol", e))?;
        if invocation.resource.as_deref() == Some("projects")
            && rows.len() == 1
            && rows[0].is_array()
        {
            Ok(rows.into_iter().next().unwrap())
        } else {
            Ok(Value::Array(rows))
        }
    } else {
        let mut value: Value =
            serde_json::from_slice(&out).map_err(|e| Failure::new("cliProtocol", e))?;
        Ok(if value["items"].is_array() {
            value["items"].take()
        } else {
            Value::Array(vec![value])
        })
    }
}

#[cfg(test)]
mod platform {
    use super::*;
    use crate::platform::Platform::*;
    use std::ffi::OsStr;

    #[test]
    fn host_cli_uses_the_engine_and_never_offers_a_profile_repair() {
        let mut state = State::new(Default::default());
        state.request.profile = None;
        for (os, default) in [(LinuxHost, "unix:///var/run/docker.sock"), (Wsl, "npipe:////./pipe/docker_engine")] {
            for (input, expected) in [(None, default), (Some(""), default), (Some("tcp://localhost:2375"), "tcp://localhost:2375")] {
                let inv = parse_for("", &state, os, input.map(OsStr::new)).unwrap();
                assert_eq!(inv.args, ["--host", expected, "ps"]);
                assert_eq!(inv.hamn_profile, None);
                assert_eq!(inv.target, format!("--host {expected}"));
            }
            let explicit = parse_for("docker --context remote ps", &state, os, None).unwrap();
            assert_eq!(explicit.args, ["--context", "remote", "ps"]);
            let secret = OsStr::new("tcp://user:password@localhost:2375");
            let Err(error) = parse_for("ps", &state, os, Some(secret)) else {
                panic!("credentials must not reach the process arguments or screen");
            };
            assert!(!error.message.contains("password"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// A directory of its own for one test, removed even when the test fails.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            // `create_dir` fails on an existing path, so a run never takes
            // over or removes a directory it did not make.
            let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
            let root = std::env::temp_dir()
                .join(format!("hamn-native-{}-{nanos}-{name}", std::process::id()));
            std::fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn directory(&self, name: &str) -> PathBuf {
            let directory = self.0.join(name);
            std::fs::create_dir_all(&directory).unwrap();
            directory
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    /// An executable `name`. Unix only: what Windows runs depends on the
    /// caller's PATHEXT, which the `go_lookpath_names` tests cover.
    #[cfg(unix)]
    fn program(directory: &std::path::Path, name: &str) {
        use std::os::unix::fs::PermissionsExt;
        let file = directory.join(name);
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn plugin_lookup_tries_only_kubectl_underscore_names() {
        let scratch = Scratch::new("underscore-names");
        let args = ["pods", "web-api"].map(String::from);
        let hyphen = scratch.directory("hyphen");
        program(&hyphen, "kubectl-pods-web-api");
        assert!(!plugin_on_path(&[hyphen], &args, false));
        let underscore = scratch.directory("underscore");
        program(&underscore, "kubectl-pods-web_api");
        assert!(plugin_on_path(&[underscore], &args, false));
    }
    #[cfg(unix)]
    #[test]
    fn plugin_lookup_keeps_user_underscores() {
        let scratch = Scratch::new("user-underscores");
        let directory = scratch.directory("bin");
        program(&directory, "kubectl-pods-web_api");
        let args = ["pods", "web_api"].map(String::from);
        assert!(plugin_on_path(&[directory], &args, false));
    }
    /// A holds a directory `docker.exe`, B a file `docker.exe`.
    fn same_named_directory(scratch: &Scratch) -> (PathBuf, PathBuf) {
        let a = scratch.directory("a");
        std::fs::create_dir(a.join("docker.exe")).unwrap();
        let b = scratch.directory("b");
        std::fs::write(b.join("docker.exe"), "").unwrap();
        (a, b)
    }
    #[test]
    fn rust_spawn_search_stops_at_a_same_named_directory() {
        let scratch = Scratch::new("spawn-directory");
        let (a, b) = same_named_directory(&scratch);
        let names = rust_spawn_names("docker");
        let finds = |list: &[PathBuf]| windows_search_finds(list, &names, Lookup::RustSpawn);
        assert!(!finds(&[a.clone(), b.clone()]));
        assert!(finds(&[b, a]));
    }
    #[test]
    fn rust_spawn_path_returns_the_first_file_match() {
        let scratch = Scratch::new("spawn-path");
        let (a, b) = same_named_directory(&scratch);
        let names = rust_spawn_names("docker");
        assert_eq!(rust_spawn_path_in(&[a.clone(), b.clone()], &names), None);
        assert_eq!(rust_spawn_path_in(&[b.clone(), a], &names), Some(b.join("docker.exe")));
    }
    #[cfg(unix)]
    #[test]
    fn rust_spawn_search_stops_at_a_broken_link() {
        let scratch = Scratch::new("spawn-broken-link");
        let a = scratch.directory("a");
        std::os::unix::fs::symlink(a.join("missing"), a.join("docker.exe")).unwrap();
        let b = scratch.directory("b");
        std::fs::write(b.join("docker.exe"), "").unwrap();
        let names = rust_spawn_names("docker");
        assert!(!windows_search_finds(&[a, b], &names, Lookup::RustSpawn));
    }
    #[test]
    fn go_lookpath_skips_a_same_named_directory() {
        let scratch = Scratch::new("lookpath-directory");
        let (a, b) = same_named_directory(&scratch);
        let names = go_lookpath_names("docker", None);
        assert!(windows_search_finds(&[a, b], &names, Lookup::GoLookPath));
    }
    #[test]
    fn windows_rust_spawn_adds_exe_only_to_a_name_without_an_extension() {
        assert_eq!(rust_spawn_names("docker"), ["docker.exe"]);
        assert_eq!(rust_spawn_names("docker.cmd"), ["docker.cmd"]);
    }
    #[test]
    fn windows_plugin_search_tries_the_current_directory_before_path() {
        let path = std::env::join_paths(["/a", "/b"]).unwrap();
        let dirs = |list: &[&str]| list.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            go_lookpath_directories(Some(&path), true),
            dirs(&[".", "/a", "/b"])
        );
        assert_eq!(
            go_lookpath_directories(Some(&path), false),
            dirs(&["/a", "/b"])
        );
        // Go checks the current directory even when PATH is unset.
        assert_eq!(go_lookpath_directories(None, true), dirs(&["."]));
        assert!(go_lookpath_directories(None, false).is_empty());
    }
    #[test]
    fn windows_spawn_search_tries_hamn_and_system_directories_before_path() {
        let path = std::env::join_paths(["/p"]).unwrap();
        let dirs = |list: &[&str]| list.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            rust_spawn_directories(
                Some("/hamn".into()),
                [Some("/system32".into()), Some("/windows".into())],
                Some(&path),
            ),
            dirs(&["/hamn", "/system32", "/windows", "/p"])
        );
        assert_eq!(
            rust_spawn_directories(None, [None, Some("/windows".into())], None),
            dirs(&["/windows"])
        );
    }
    #[test]
    fn windows_go_lookpath_follows_pathext_like_kubectl() {
        let defaults = [
            "kubectl-pods.com",
            "kubectl-pods.exe",
            "kubectl-pods.bat",
            "kubectl-pods.cmd",
        ];
        assert_eq!(go_lookpath_names("kubectl-pods", None), defaults);
        assert_eq!(go_lookpath_names("kubectl-pods", Some("")), defaults);
        assert_eq!(
            go_lookpath_names("kubectl-pods", Some(".EXE;;CMD")),
            ["kubectl-pods.exe", "kubectl-pods.cmd"]
        );
        assert_eq!(
            go_lookpath_names("kubectl-pods", Some(";")),
            ["kubectl-pods"]
        );
        assert_eq!(
            go_lookpath_names("kubectl-pods-inspect.exe", Some(".EXE")),
            ["kubectl-pods-inspect.exe", "kubectl-pods-inspect.exe.exe"]
        );
    }
    #[test]
    fn only_daemon_connection_failures_count_as_an_unreachable_docker() {
        // Docker CLI 29.8.1 output for a missing socket and for a socket that
        // accepts and closes, plus the earlier release's wording.
        for stderr in [
            "failed to connect to the docker API at unix:///home/.hamn/default/docker.sock; check if the path is correct and if the daemon is running: dial unix /home/.hamn/default/docker.sock: connect: no such file or directory",
            "error during connect: Get \"http://%2Fhome%2F.hamn%2Fdefault%2Fdocker.sock/v1.56/containers/json\": EOF",
            "Cannot connect to the Docker daemon at unix:///var/run/docker.sock. Is the docker daemon running?",
            "error during connect: this error may indicate that the docker daemon is not running: open //./pipe/docker_engine",
        ] {
            assert!(docker_unreachable(stderr), "{stderr}");
        }
        for stderr in [
            "unknown flag: --bogus-flag\n\nUsage:  docker ps [OPTIONS]",
            "docker: unknown command: docker compose\n\nRun 'docker --help' for more information",
            "permission denied while trying to connect to the docker API at unix:///var/run/docker.sock",
            "Error response from daemon: page not found",
            "",
        ] {
            assert!(!docker_unreachable(stderr), "{stderr}");
        }
    }
    #[test]
    fn structured_queries_keep_full_ids_and_generic_resources_readable() {
        let mut state = State::new(Default::default());
        state.workspace = Workspace::Containers;
        for input in ["ps", "images", "network ls"] {
            let query = parse(input, &state).unwrap();
            let command = query.command(true);
            assert!(command.as_std().get_args().any(|arg| arg == "--no-trunc"));
            assert!(
                !query
                    .command(false)
                    .as_std()
                    .get_args()
                    .any(|arg| arg == "--no-trunc")
            );
        }
        let projects = parse("compose ls", &state).unwrap();
        assert_eq!(projects.resource.as_deref(), Some("projects"));
        assert!(
            projects
                .command(true)
                .as_std()
                .get_args()
                .any(|arg| arg == "json")
        );
        for input in ["volume ls", "context ls"] {
            assert!(
                !parse(input, &state)
                    .unwrap()
                    .command(true)
                    .as_std()
                    .get_args()
                    .any(|arg| arg == "--no-trunc")
            );
        }
        state.workspace = Workspace::Kubernetes;
        assert_eq!(
            parse("get certificates.cert-manager.io -l app=test", &state)
                .unwrap()
                .resource
                .as_deref(),
            Some("certificates.cert-manager.io")
        );
        assert!(
            parse("get certificates.cert-manager.io -o yaml", &state)
                .unwrap()
                .resource
                .is_none()
        );
        assert!(
            parse("get pods,services", &state)
                .unwrap()
                .resource
                .is_none()
        );
    }
    #[test]
    fn consumed_values_cannot_override_ui_scope_or_select_output_mode() {
        let mut state = State::new(Default::default());
        state.workspace = Workspace::Kubernetes;
        state.request.context = Some("ui-cluster".into());
        state.request.namespace = Some("ui-ns".into());
        state.request.kubeconfig = Some("/fixture/config".into());
        assert_eq!(
            parse("--log-flush-frequency 10s get pods", &state)
                .unwrap()
                .resource
                .as_deref(),
            Some("pods")
        );
        for value in [
            "-nteam",
            "--namespace=team",
            "--context=other",
            "--kubeconfig=other",
            "-oyaml",
            "--watch",
            "--help",
            "-A",
            "--",
        ] {
            for separator in [" ", "="] {
                let input = format!("get pods --as reviewer --as-group{separator}{value}");
                let invocation = parse(&input, &state).unwrap();
                assert_eq!(
                    &invocation.args[..6],
                    [
                        "--context",
                        "ui-cluster",
                        "--namespace",
                        "ui-ns",
                        "--kubeconfig",
                        "/fixture/config"
                    ],
                    "{input}"
                );
                assert!(invocation.args.ends_with(&split_command(&input).unwrap()));
                // A literal -- value must not disable structured queries either.
                assert_eq!(invocation.resource.as_deref(), Some("pods"), "{input}");
                assert_eq!(
                    invocation.target,
                    "--context ui-cluster  --namespace ui-ns  --kubeconfig /fixture/config",
                    "{input}"
                );
            }
        }
        state.workspace = Workspace::Containers;
        state.docker_context = Some("ui-docker".into());
        state.docker_config = Some("/fixture/docker".into());
        for input in [
            "--tlscert -Hliteral ps",
            "--tlskey --config=literal ps",
            "ps -af label=q",
            "ps -aflabel=q",
            "ps --filter -q",
            "ps -l",
        ] {
            let invocation = parse(input, &state).unwrap();
            assert_eq!(
                &invocation.args[..4],
                ["--config", "/fixture/docker", "--context", "ui-docker"],
                "{input}"
            );
            assert_eq!(
                invocation.resource.as_deref(),
                Some("containers"),
                "{input}"
            );
            assert!(invocation.args.ends_with(&split_command(input).unwrap()));
        }
        for input in [
            "ps -aq",
            "ps -l --format '{{.Names}}'",
            "-l debug ps -q",
            "images --digests",
            "image ls --digests=false",
            "image list --tree",
            "images --digests=true --digests=false",
            "images --no-trunc",
            "ps --no-trunc",
            "network ls --no-trunc",
        ] {
            let invocation = parse(input, &state).unwrap();
            assert!(invocation.resource.is_none(), "{input}");
            assert!(invocation.args.ends_with(&split_command(input).unwrap()));
        }
        assert_eq!(
            parse("images --filter --digests", &state)
                .unwrap()
                .resource
                .as_deref(),
            Some("images")
        );
        let child = parse("compose --config child.yml version", &state).unwrap();
        assert_eq!(&child.args[..2], ["--config", "/fixture/docker"]);
    }
    #[test]
    fn builtin_command_values_and_boolean_aliases_preserve_native_target_defaults() {
        let mut state = State::new(Default::default());
        state.workspace = Workspace::Kubernetes;
        state.request.context = Some("ui-cluster".into());
        state.request.namespace = Some("ui-ns".into());
        state.request.kubeconfig = Some("/fixture/config".into());
        for option in [
            "--from-literal",
            "--from-file",
            "--from-env-file",
            "--field-manager",
        ] {
            for value in ["--namespace=value", "--context=value", "--kubeconfig=value"] {
                for separator in [" ", "="] {
                    let text = format!(
                        "create configmap example {option}{separator}{value} --dry-run=client --validate=false -o yaml"
                    );
                    let invocation = parse(&text, &state).unwrap();
                    assert_eq!(
                        &invocation.args[..6],
                        [
                            "--context",
                            "ui-cluster",
                            "--namespace",
                            "ui-ns",
                            "--kubeconfig",
                            "/fixture/config"
                        ],
                        "{text}"
                    );
                    assert_eq!(
                        invocation.target,
                        "--context ui-cluster  --namespace ui-ns  --kubeconfig /fixture/config",
                        "{text}"
                    );
                    assert!(invocation.resource.is_none());
                    assert!(invocation.args.ends_with(&split_command(&text).unwrap()));
                }
            }
        }
        for text in [
            "logs pod -fp --namespace explicit",
            "logs pod --prefix --namespace explicit",
            "run pod --command --namespace explicit",
            "top pod --containers --namespace explicit",
            "create configmap example --dry-run --validate --namespace explicit",
            "delete pod example --cascade --namespace explicit",
        ] {
            let invocation = parse(text, &state).unwrap();
            assert!(!invocation.args.contains(&"ui-ns".into()), "{text}");
            assert!(
                invocation.target.contains("--namespace explicit"),
                "{text}: {}",
                invocation.target
            );
        }
        for text in [
            "proxy -w --context=literal",
            "proxy -p --namespace=literal",
            "patch pod example -p --namespace=literal",
        ] {
            let invocation = parse(text, &state).unwrap();
            assert_eq!(
                &invocation.args[..4],
                ["--context", "ui-cluster", "--namespace", "ui-ns"],
                "{text}"
            );
            assert!(!invocation.target.contains("literal"), "{text}");
        }
    }
    #[test]
    fn namespace_defaults_and_headers_follow_the_last_all_namespaces_boolean() {
        let mut state = State::new(Default::default());
        state.workspace = Workspace::Kubernetes;
        state.request.context = Some("ui-cluster".into());
        state.request.namespace = Some("ui-ns".into());
        for (flags, all) in [
            ("--all-namespaces=false", false),
            ("-A=false", false),
            ("-A --all-namespaces=false", false),
            ("--all-namespaces=false -A", true),
            ("-AA=false", false),
            ("-A=false -A", true),
            ("--selector --all-namespaces=true", false),
            ("-l -A", false),
        ] {
            let command = format!("get pods {flags}");
            let invocation = parse(&command, &state).unwrap();
            assert_eq!(
                invocation.target.contains("all namespaces"),
                all,
                "{command}"
            );
            assert_eq!(
                invocation.args.contains(&"--namespace".into()),
                !all,
                "{command}"
            );
            assert!(invocation.args.ends_with(&split_command(&command).unwrap()));
        }
        for value in [
            "1", "t", "T", "true", "TRUE", "True", "0", "f", "F", "false", "FALSE", "False",
        ] {
            let invocation = parse(&format!("get pods -A={value}"), &state).unwrap();
            assert_eq!(
                invocation.target.contains("all namespaces"),
                docker_bool(value)
            );
        }
    }
    #[test]
    fn all_toggle_preserves_other_flags_values_and_last_boolean_precedence() {
        let mut state = State::new(Default::default());
        state.docker_context = Some("--all=true".into());
        for (text, initial) in [
            ("ps -as", true),
            ("ps -sa=false", false),
            ("ps -a=true", true),
            ("ps --all=true --all=false", false),
            ("ps --all=false -as", true),
            ("container list -asf label=a", true),
            ("ps -sf label=a", false),
            ("ps -sn5", false),
            ("ps -san5", true),
            ("ps --filter --all=true", false),
            ("ps -éa", false),
            ("ps", false),
        ] {
            let mut invocation = parse(text, &state).unwrap();
            let original = invocation.args.clone();
            for (round, value) in [!initial, initial, !initial].into_iter().enumerate() {
                toggle_all(&mut invocation);
                assert_eq!(
                    invocation.args.last().unwrap(),
                    &format!("--all={value}"),
                    "{text}, round {round}"
                );
                let retained = if text.ends_with("--all=false") {
                    original.len() - 1
                } else {
                    original.len()
                };
                assert_eq!(invocation.args[..retained], original[..retained], "{text}");
                assert!(invocation.args.len() <= original.len() + 1, "{text}");
            }
        }
        for value in [
            "1", "t", "T", "true", "TRUE", "True", "0", "f", "F", "false", "FALSE", "False",
        ] {
            for spelling in ["--all", "-a", "-sa"] {
                let mut invocation = parse(&format!("ps {spelling}={value}"), &state).unwrap();
                toggle_all(&mut invocation);
                assert_eq!(
                    invocation.args.last().unwrap(),
                    &format!("--all={}", !docker_bool(value))
                );
            }
        }
    }
    #[test]
    fn native_arguments_preserve_scope_output_and_plugin_semantics() {
        let mut state = State::new(Default::default());
        assert_eq!(
            command_workspace("  kubectl\tget pods", Workspace::Containers),
            Workspace::Kubernetes
        );
        assert_eq!(
            command_workspace("docker", Workspace::Kubernetes),
            Workspace::Containers
        );
        assert!(parse("docker", &state).unwrap().resource.is_none());
        assert!(parse("kubectl", &state).unwrap().resource.is_none());
        state.docker_context = Some("ui-selected".into());
        for command in [
            "ps",
            "docker ps -a --filter 'label=app=api'",
            "images",
            "volume ls",
            "network ls",
        ] {
            let invocation = parse(command, &state).unwrap();
            assert_eq!(&invocation.args[..2], ["--context", "ui-selected"]);
            assert!(invocation.resource.is_some());
        }
        for command in [
            "ps -aq",
            "ps --format '{{.Names}}'",
            "compose up",
            "buildx build .",
            "exec -it app sh -c 'echo done'",
            "logs -f app",
        ] {
            let invocation = parse(command, &state).unwrap();
            assert_eq!(&invocation.args[..2], ["--context", "ui-selected"]);
            assert!(invocation.resource.is_none());
        }
        let mut filtered = parse("ps -a --filter 'label=app=api'", &state).unwrap();
        toggle_all(&mut filtered);
        assert_eq!(filtered.args.last().unwrap(), "--all=false");
        assert!(filtered.args.iter().any(|s| s == "label=app=api"));
        toggle_all(&mut filtered);
        assert_eq!(filtered.args.last().unwrap(), "--all=true");
        let invocation = parse("docker --host unix:///explicit ps -a", &state).unwrap();
        assert_eq!(invocation.args, ["--host", "unix:///explicit", "ps", "-a"]);
        assert_eq!(
            parse("docker context use external", &state).unwrap().args,
            ["context", "use", "external"]
        );
        state.workspace = Workspace::Kubernetes;
        state.request.context = Some("ui-cluster".into());
        state.request.namespace = Some("ui-ns".into());
        assert_eq!(
            parse("get pods -A", &state).unwrap().args,
            ["--context", "ui-cluster", "get", "pods", "-A"]
        );
        assert_eq!(
            parse("kubectl get pods --context explicit", &state)
                .unwrap()
                .args,
            ["get", "pods", "--context", "explicit"]
        );
        assert_eq!(
            parse("--kubeconfig '/tmp/my config' get pods", &state)
                .unwrap()
                .args,
            ["--kubeconfig", "/tmp/my config", "get", "pods"]
        );
        assert!(parse("get pods -oyaml", &state).unwrap().resource.is_none());
        assert!(
            parse("get pods --watch", &state)
                .unwrap()
                .resource
                .is_none()
        );
        for flags in [
            "-Aoyaml",
            "-Ao yaml",
            "-Aw",
            "-Aw=false",
            "-ALapp",
            "-Ah",
            "-lapp=web -Aw",
        ] {
            let command = format!("get pods {flags}");
            let invocation = parse(&command, &state).unwrap();
            assert!(invocation.resource.is_none(), "{command}");
            assert!(
                !invocation
                    .command(true)
                    .as_std()
                    .get_args()
                    .any(|arg| arg == "json")
            );
        }
        for flags in [
            "-A",
            "-Alapp=web",
            "-Al app=web",
            "-nwork",
            "--selector app=web",
        ] {
            assert!(
                parse(&format!("get pods {flags}"), &state)
                    .unwrap()
                    .resource
                    .is_some(),
                "{flags}"
            );
        }
        assert!(
            parse("custom-plugin --custom-option", &state)
                .unwrap()
                .resource
                .is_none()
        );
        assert_eq!(
            parse("kubectl config current-context", &state)
                .unwrap()
                .args,
            ["config", "current-context"]
        );
    }

    #[test]
    fn view_aliases_become_their_list_command_and_keep_the_rest() {
        let mut state = State::new(Default::default());
        state.docker_context = Some("ui-selected".into());
        for (command, args, resource) in [
            ("containers -a", vec!["ps", "-a"], "containers"),
            ("volumes", vec!["volume", "ls"], "volumes"),
            (
                "networks --filter driver=bridge",
                vec!["network", "ls", "--filter", "driver=bridge"],
                "networks",
            ),
            ("docker volumes", vec!["volume", "ls"], "volumes"),
            // Only the first word is an alias.
            ("volume ls", vec!["volume", "ls"], "volumes"),
        ] {
            let invocation = parse(command, &state).unwrap();
            assert_eq!(
                invocation.args[..2],
                ["--context", "ui-selected"],
                "{command}"
            );
            assert_eq!(invocation.args[2..], args, "{command}");
            assert_eq!(invocation.resource.as_deref(), Some(resource), "{command}");
        }
        // An alias in another position is an argument of the command.
        let invocation = parse("image ls containers", &state).unwrap();
        assert_eq!(invocation.args[2..], ["image", "ls", "containers"]);
        state.workspace = Workspace::Kubernetes;
        state.request.context = Some("dev".into());
        for (command, args) in [
            ("po -A", vec!["get", "po", "-A"]),
            ("kubectl deployments", vec!["get", "deployments"]),
            ("svc", vec!["get", "svc"]),
        ] {
            let invocation = parse(command, &state).unwrap();
            assert_eq!(invocation.args[..2], ["--context", "dev"], "{command}");
            assert_eq!(invocation.args[2..], args, "{command}");
            assert!(invocation.resource.is_some(), "{command}");
        }
        // Docker's aliases are not kubectl's.
        assert!(parse("volumes", &state).unwrap().resource.is_none());
    }
}
