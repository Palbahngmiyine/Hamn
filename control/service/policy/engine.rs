//! Which engine a service uses, and what the engine says of itself
//! (requirements.md 12.15, 13.7 and 15.2, design.md 17.7).
//!
//! An engine is another program: its answers are read with a size limit, and
//! no text of it reaches a message unshortened.
#![cfg_attr(not(test), allow(dead_code, reason = "tasks 15 and 16 use it"))]
use super::{resources::Abilities, system::System};
use serde_json::Value;
use std::fmt;

/// The address of an engine on this computer, as it is recorded. An engine
/// that is chosen again must have an equal one; the case of a pipe name means
/// nothing to Windows. Addresses that differ can still lead to one engine:
/// through a link, or by the two pipes of Docker Desktop. See
/// `accounting::Other`.
#[derive(Clone, Debug)]
pub enum Address {
    /// The absolute path of a Unix socket.
    Unix(String),
    /// The name of a named pipe of this computer.
    Pipe(String),
}

impl PartialEq for Address {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Unix(path), Self::Unix(other)) => path == other,
            (Self::Pipe(name), Self::Pipe(other)) => name.eq_ignore_ascii_case(other),
            (Self::Unix(_), Self::Pipe(_)) | (Self::Pipe(_), Self::Unix(_)) => false,
        }
    }
}

impl Eq for Address {}

impl fmt::Display for Address {
    /// As `DOCKER_HOST` has it.
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "unix://{path}"),
            Self::Pipe(name) => write!(f, "npipe:////./pipe/{name}"),
        }
    }
}

/// Why an address is refused. It holds nothing of the address, which can have
/// a password in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotLocal {
    Remote,
    /// No address of an engine on this system.
    Form(System),
}

impl fmt::Display for NotLocal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Remote => "the Docker Engine is on another computer or reached over the network; services need an engine on this computer",
            Self::Form(System::Linux) => "the address of the Docker Engine must be unix:// and the absolute path of a socket",
            Self::Form(System::Windows) => "the address of the Docker Engine must be npipe:////./pipe/ and the name of a pipe",
        })
    }
}

/// The bytes that fit a Unix socket address of Linux.
const SOCKET_PATH_MAX: usize = 107;

/// Judges an address by its form alone: `platform::host_endpoint` gives it
/// from `DOCKER_HOST` or the default. For the engine of a WSL distribution it
/// is what `docker context inspect` said there, with `System::Linux`.
///
/// `tcp://` is refused for this computer too. A Unix socket can still lead to
/// another computer (`ssh -L`); the `boot_id` of its kernel shows that.
pub fn local_address(system: System, endpoint: &str) -> Result<Address, NotLocal> {
    let form = NotLocal::Form(system);
    let (scheme, rest) = endpoint.split_once("://").ok_or(form)?;
    let clean = !rest.chars().any(char::is_control);
    match (system, scheme) {
        (_, "tcp" | "ssh" | "http" | "https") => Err(NotLocal::Remote),
        (System::Linux, "unix") => {
            let path = rest.starts_with('/') && !rest.ends_with('/') && rest.len() <= SOCKET_PATH_MAX;
            if clean && path { Ok(Address::Unix(rest.into())) } else { Err(form) }
        }
        (System::Windows, "npipe") => {
            let rest = rest.replace('\\', "/");
            let (computer, name) = rest.strip_prefix("//").and_then(|rest| rest.split_once("/pipe/")).ok_or(form)?;
            // Windows resolves dots in this form of a path, and drops them and
            // blanks at an end: `../UNC/server/pipe/a` is on another computer.
            let leads_away = name.split('/').any(|part| part.trim_matches(['.', ' ']).is_empty());
            if !clean || leads_away || computer.is_empty() || computer.contains('/') {
                Err(form)
            } else if computer != "." {
                Err(NotLocal::Remote)
            } else {
                Ok(Address::Pipe(name.into()))
            }
        }
        _ => Err(form),
    }
}

/// The engine that `image.profile` means on Windows. On Linux every name means
/// the one engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Choice<'a> {
    /// `DOCKER_HOST` or the default pipe. `hidden` is a distribution that is
    /// called `default` itself and cannot be chosen: say so.
    Host { hidden: Option<&'a str> },
    /// The engine in this distribution, named as WSL names it.
    Distribution(&'a str),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoEngine {
    /// Neither `default` nor a distribution.
    Unknown,
    /// A WSL 1 distribution, which runs no engine.
    Version1,
}

impl fmt::Display for NoEngine {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::Unknown => "image.profile must be default or the name of a WSL 2 distribution",
            Self::Version1 => "image.profile names a WSL 1 distribution; a service needs WSL 2",
        })
    }
}

/// Chooses among the installed distributions, each with its WSL version.
/// Names are compared as WSL does, ignoring ASCII case; `default` itself is a
/// word of Hamn and has one spelling.
pub fn choose<'a>(profile: &str, distributions: &[(&'a str, u8)]) -> Result<Choice<'a>, NoEngine> {
    let find = |name: &str| distributions.iter().find(|(known, _)| known.eq_ignore_ascii_case(name));
    if profile == "default" {
        return Ok(Choice::Host { hidden: find(profile).map(|(name, _)| *name) });
    }
    match find(profile) {
        Some((name, _)) if name.eq_ignore_ascii_case("default") => Err(NoEngine::Unknown),
        Some((name, 2)) => Ok(Choice::Distribution(name)),
        Some(_) => Err(NoEngine::Version1),
        None => Err(NoEngine::Unknown),
    }
}

/// The platforms of images that Hamn has a connection helper for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Architecture {
    Amd64,
    Arm64,
}

impl Architecture {
    /// The platform to build for and to require of an image.
    pub fn platform(self) -> &'static str {
        match self {
            Self::Amd64 => "linux/amd64",
            Self::Arm64 => "linux/arm64",
        }
    }
}

/// `/version`, as far as it is used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub version: String,
    pub architecture: Architecture,
}

/// `/info`, as far as it is used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub architecture: Architecture,
    /// `MemTotal`: all memory of the engine's kernel.
    pub total_memory_bytes: u64,
    /// What `resources::limits` needs. An engine without a memory limit is
    /// refused there.
    pub abilities: Abilities,
    pub rootless: bool,
    /// That of Docker Desktop, which a WSL distribution can have a socket of and
    /// which goes on without it.
    pub is_docker_desktop: bool,
    /// The user and the group that files of root in a container have for the
    /// engine: 0 and 0, but with `userns-remap` the first of those that it maps
    /// its containers to. It names them only in its folder
    /// (`/var/lib/docker/100000.100000`). `None`: it maps them, and the folder
    /// does not say to which.
    pub root_owner: Option<(u64, u64)>,
    /// `FirewallBackend` as JSON, to compare with what it was. It says nothing
    /// about whether networks are kept apart. `None` before Docker 28.
    pub firewall: Option<String>,
}

/// Why an engine cannot run services.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unusable {
    /// The answer to this request is larger than [`ANSWER_MAX`] or no JSON.
    Answer(&'static str),
    /// This field of it is missing or no value that can be.
    Field(&'static str, &'static str),
    /// It runs containers of this system.
    System(String),
    Architecture(String),
}

impl fmt::Display for Unusable {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Answer(request) => write!(f, "cannot read the answer of the Docker Engine to {request}"),
            Self::Field(request, field) => {
                write!(f, "cannot read {field} in the answer of the Docker Engine to {request}")
            }
            Self::System(system) => write!(f, "the Docker Engine runs {system} containers; a service needs linux"),
            Self::Architecture(architecture) => {
                write!(f, "the Docker Engine is for {architecture}; Hamn supports linux/amd64 and linux/arm64")
            }
        }
    }
}

/// The most bytes of an answer that are read. Stop receiving after it. The
/// `/info` of Docker 29 has about 9 KB.
pub const ANSWER_MAX: usize = 1 << 20;
const VERSION_MAX: usize = 128;
const FIREWALL_MAX: usize = 4096;

pub fn read_version(answer: &[u8]) -> Result<Version, Unusable> {
    let answer = Answer::read("/version", answer)?;
    let architecture = answer.architecture("Os", "Arch")?;
    let version = answer.text("Version")?;
    if !(1..=VERSION_MAX).contains(&version.len()) || !version.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err(answer.bad("Version"));
    }
    Ok(Version { version: version.into(), architecture })
}

pub fn read_info(answer: &[u8]) -> Result<Info, Unusable> {
    let answer = Answer::read("/info", answer)?;
    let architecture = answer.architecture("OSType", "Architecture")?;
    let abilities = Abilities {
        memory: answer.boolean("MemoryLimit")?,
        swap: answer.boolean("SwapLimit")?,
        cpu: answer.boolean("CpuCfsPeriod")? & answer.boolean("CpuCfsQuota")?,
        cpus: u32::try_from(answer.positive("NCPU")?).map_err(|_| answer.bad("NCPU"))?,
    };
    let options = match answer.get("SecurityOptions") {
        None => &[],
        Some(options) => options.as_array().ok_or(answer.bad("SecurityOptions"))?.as_slice(),
    };
    let has = |name: &str| {
        options.iter().filter_map(Value::as_str).any(|option| option.split(',').any(|part| part == name))
    };
    let rootless = has("name=rootless");
    // Not seen on a device: what `docker info` shows there by its documentation.
    let is_docker_desktop = answer.get("OperatingSystem").and_then(Value::as_str) == Some("Docker Desktop");
    let root_owner = if has("name=userns") {
        answer.get("DockerRootDir").and_then(Value::as_str).and_then(first_ids)
    } else {
        Some((0, 0))
    };
    let firewall = answer.get("FirewallBackend").map(Value::to_string);
    if firewall.as_ref().is_some_and(|firewall| firewall.len() > FIREWALL_MAX) {
        return Err(answer.bad("FirewallBackend"));
    }
    Ok(Info { architecture, total_memory_bytes: answer.positive("MemTotal")?, abilities, rootless, is_docker_desktop, root_owner, firewall })
}

/// Of the folder `.../<user>.<group>`.
fn first_ids(folder: &str) -> Option<(u64, u64)> {
    let (user, group) = folder.rsplit('/').next()?.split_once('.')?;
    let id = |text: &str| text.parse::<u32>().ok().map(u64::from);
    Some((id(user)?, id(group)?))
}

struct Answer {
    request: &'static str,
    value: Value,
}

impl Answer {
    fn read(request: &'static str, answer: &[u8]) -> Result<Self, Unusable> {
        if answer.len() > ANSWER_MAX {
            return Err(Unusable::Answer(request));
        }
        // The error of the parser quotes the answer, so it is not passed on.
        match serde_json::from_slice(answer) {
            Ok(value @ Value::Object(_)) => Ok(Self { request, value }),
            _ => Err(Unusable::Answer(request)),
        }
    }

    fn bad(&self, field: &'static str) -> Unusable {
        Unusable::Field(self.request, field)
    }

    /// A null is the same as nothing: Go writes empty lists so.
    fn get(&self, field: &str) -> Option<&Value> {
        self.value.get(field).filter(|value| !value.is_null())
    }

    fn text(&self, field: &'static str) -> Result<&str, Unusable> {
        self.get(field).and_then(Value::as_str).ok_or(self.bad(field))
    }

    fn boolean(&self, field: &'static str) -> Result<bool, Unusable> {
        self.get(field).and_then(Value::as_bool).ok_or(self.bad(field))
    }

    fn positive(&self, field: &'static str) -> Result<u64, Unusable> {
        self.get(field).and_then(Value::as_u64).filter(|number| *number > 0).ok_or(self.bad(field))
    }

    /// `/version` has the names of Go and `/info` those of the kernel.
    fn architecture(&self, system: &'static str, architecture: &'static str) -> Result<Architecture, Unusable> {
        let system = self.text(system)?;
        if system != "linux" {
            return Err(Unusable::System(shown(system)));
        }
        match self.text(architecture)? {
            "amd64" | "x86_64" => Ok(Architecture::Amd64),
            "arm64" | "aarch64" => Ok(Architecture::Arm64),
            other => Err(Unusable::Architecture(shown(other))),
        }
    }
}

/// A word of the engine for a message: short, and nothing that a terminal
/// would act on.
fn shown(text: &str) -> String {
    text.chars().take(32).map(|character| if character.is_ascii_graphic() { character } else { '?' }).collect()
}

#[cfg(test)]
mod tests {
    use super::{super::random::Random, *};
    use serde_json::json;

    /// Docker 29.1.3 (Ubuntu 24.04, arm64), without the fields that nothing
    /// here is about.
    const VERSION: &str = r#"{"Platform":{"Name":""},"Version":"29.1.3","ApiVersion":"1.52","MinAPIVersion":"1.44",
        "Os":"linux","Arch":"arm64","Components":[{"Name":"Engine","Version":"29.1.3","Details":{"Arch":"arm64"}}],
        "KernelVersion":"6.8.0-139-generic"}"#;
    const INFO: &str = r#"{"Containers":2,"Driver":"overlayfs","DriverStatus":[["driver-type","io.containerd.snapshotter.v1"]],
        "MemoryLimit":true,"SwapLimit":true,"CpuCfsPeriod":true,"CpuCfsQuota":true,"PidsLimit":true,"CgroupVersion":"2",
        "OSType":"linux","Architecture":"aarch64","NCPU":2,"MemTotal":3040645120,"GenericResources":null,
        "SecurityOptions":["name=apparmor","name=seccomp,profile=builtin","name=cgroupns"],
        "FirewallBackend":{"Driver":"iptables"},"Warnings":null}"#;

    fn changed(answer: &str, field: &str, value: Value) -> Vec<u8> {
        let mut answer: Value = serde_json::from_str(answer).unwrap();
        answer[field] = value;
        answer.to_string().into_bytes()
    }

    fn without(answer: &str, field: &str) -> Vec<u8> {
        let mut answer: Value = serde_json::from_str(answer).unwrap();
        answer.as_object_mut().unwrap().remove(field).unwrap();
        answer.to_string().into_bytes()
    }

    #[test]
    fn takes_only_engines_on_this_computer() {
        use System::*;
        let unix = |path: &str| Ok(Address::Unix(path.into()));
        let pipe = |name: &str| Ok(Address::Pipe(name.into()));
        let (remote, linux, windows) =
            (Err(NotLocal::Remote), Err(NotLocal::Form(Linux)), Err(NotLocal::Form(Windows)));
        let longest = format!("/{}", "s".repeat(106));
        let table = [
            ("unix:///var/run/docker.sock", unix("/var/run/docker.sock"), windows.clone()),
            ("unix:///run/user/1000/docker.sock", unix("/run/user/1000/docker.sock"), windows.clone()),
            ("npipe:////./pipe/docker_engine", linux.clone(), pipe("docker_engine")),
            (r"npipe://\\.\pipe\docker_engine", linux.clone(), pipe("docker_engine")),
            ("npipe:////./pipe/dockerDesktopLinuxEngine", linux.clone(), pipe("dockerDesktopLinuxEngine")),
            ("npipe:////server/pipe/docker_engine", linux.clone(), remote.clone()),
            (r"npipe://\\10.0.0.5\pipe\docker_engine", linux.clone(), remote.clone()),
            // This computer, but through the network.
            ("npipe:////localhost/pipe/docker_engine", linux.clone(), remote.clone()),
            ("tcp://192.168.1.5:2376", remote.clone(), remote.clone()),
            ("tcp://127.0.0.1:2375", remote.clone(), remote.clone()),
            ("ssh://user@server", remote.clone(), remote.clone()),
            ("http://localhost:2375", remote.clone(), remote.clone()),
            ("https://server", remote.clone(), remote.clone()),
            ("unix://docker.sock", linux.clone(), windows.clone()),
            ("unix://", linux.clone(), windows.clone()),
            ("unix:///", linux.clone(), windows.clone()),
            ("unix:///run/docker.sock\n", linux.clone(), windows.clone()),
            ("UNIX:///run/docker.sock", linux.clone(), windows.clone()),
            ("fd://3", linux.clone(), windows.clone()),
            ("/var/run/docker.sock", linux.clone(), windows.clone()),
            ("npipe:////./pipe/", linux.clone(), windows.clone()),
            ("npipe:////./pipe/a\0b", linux.clone(), windows.clone()),
            ("npipe:////pipe/docker_engine", linux.clone(), windows.clone()),
            ("npipe:///./pipe/docker_engine", linux.clone(), windows.clone()),
            ("npipe:////./a/pipe/docker_engine", linux.clone(), windows.clone()),
            ("", linux.clone(), windows.clone()),
            (&format!("unix://{longest}"), unix(&longest), windows.clone()),
            (&format!("unix://{longest}s"), linux.clone(), windows.clone()),
        ];
        for (endpoint, on_linux, on_windows) in table {
            assert_eq!(local_address(Linux, endpoint), on_linux, "{endpoint:?}");
            assert_eq!(local_address(Windows, endpoint), on_windows, "{endpoint:?}");
        }
    }

    #[test]
    fn a_recorded_address_reads_back_as_the_same_engine() {
        for (system, endpoint) in [
            (System::Linux, "unix:///var/run/docker.sock"),
            (System::Windows, "npipe:////./pipe/docker_engine"),
            (System::Windows, r"npipe://\\.\pipe\docker_engine"),
        ] {
            let address = local_address(system, endpoint).unwrap();
            assert_eq!(local_address(system, &address.to_string()), Ok(address));
        }
        use crate::platform::{Platform, host_endpoint};
        for (system, platform) in [(System::Linux, Platform::LinuxHost), (System::Windows, Platform::Wsl)] {
            assert!(local_address(system, &host_endpoint(platform, None).unwrap()).is_ok());
        }
    }

    /// Windows resolves `..` in a path below `\\.\`, so that such a name leaves
    /// the pipes of this computer: `\\.\UNC\server\...` is another one.
    #[test]
    fn a_pipe_name_cannot_lead_away_from_the_pipes_of_this_computer() {
        for name in ["../UNC/server/pipe/docker_engine", "a/../../UNC/server/pipe/docker_engine", "..", ".", "a/..", "a/./b",
            "a//b", "/a", "a/", ".. /a", " ", "...", "a/. ."] {
            for endpoint in [format!("npipe:////./pipe/{name}"), format!(r"npipe://\\.\pipe\{}", name.replace('/', r"\"))] {
                let refused = Err(NotLocal::Form(System::Windows));
                assert_eq!(local_address(System::Windows, &endpoint), refused, "{endpoint}");
            }
        }
        for name in ["ProtectedPrefix/Administrators/docker", ".docker", "docker..engine", "podman-machine-default"] {
            let expected = Ok(Address::Pipe(name.into()));
            assert_eq!(local_address(System::Windows, &format!("npipe:////./pipe/{name}")), expected);
        }
    }

    /// Requirement 13.17 compares the recorded engine with the one that is
    /// chosen now.
    #[test]
    fn the_case_of_a_pipe_name_makes_no_other_engine_but_that_of_a_path_does() {
        let address = |system, endpoint: &str| local_address(system, endpoint).unwrap();
        let pipe = |name: &str| address(System::Windows, &format!("npipe:////./pipe/{name}"));
        assert_eq!(pipe("docker_engine"), pipe("Docker_Engine"));
        assert_ne!(pipe("docker_engine"), pipe("dockerDesktopLinuxEngine"));
        let unix = |path: &str| address(System::Linux, &format!("unix://{path}"));
        assert_ne!(unix("/run/docker.sock"), unix("/run/Docker.sock"));
        assert_ne!(unix("/docker_engine"), pipe("docker_engine"));
    }

    /// Requirement 15.2.
    #[test]
    fn a_name_chooses_the_host_or_a_wsl_2_distribution() {
        let installed = [("Ubuntu-24.04", 2), ("legacy", 1)];
        assert_eq!(choose("default", &installed), Ok(Choice::Host { hidden: None }));
        assert_eq!(choose("ubuntu-24.04", &installed), Ok(Choice::Distribution("Ubuntu-24.04")));
        assert_eq!(choose("Legacy", &installed), Err(NoEngine::Version1));
        assert_eq!(choose("ubuntu", &installed), Err(NoEngine::Unknown));
        assert_eq!(choose("default", &[]), Ok(Choice::Host { hidden: None }));
        // A distribution with the name of Hamn's word cannot be chosen.
        let named_default = [("Default", 2)];
        assert_eq!(choose("default", &named_default), Ok(Choice::Host { hidden: Some("Default") }));
        assert_eq!(choose("Default", &named_default), Err(NoEngine::Unknown));
        assert_eq!(choose("DEFAULT", &installed), Err(NoEngine::Unknown));
    }

    #[test]
    fn reads_the_answers_of_an_engine() {
        assert_eq!(
            read_version(VERSION.as_bytes()),
            Ok(Version { version: "29.1.3".into(), architecture: Architecture::Arm64 })
        );
        let info = read_info(INFO.as_bytes()).unwrap();
        assert_eq!(info.architecture.platform(), "linux/arm64");
        assert_eq!(info.total_memory_bytes, 3_040_645_120);
        let Abilities { memory, swap, cpu, cpus } = info.abilities;
        assert_eq!((memory, swap, cpu, cpus), (true, true, true, 2));
        assert!(!info.rootless);
        assert_eq!(info.root_owner, Some((0, 0)));
        assert_eq!(info.firewall.as_deref(), Some(r#"{"Driver":"iptables"}"#));
    }

    #[test]
    fn both_answers_name_the_architecture_in_their_own_way() {
        for (names, platform) in [(["amd64", "x86_64"], "linux/amd64"), (["arm64", "aarch64"], "linux/arm64")] {
            for name in names {
                let version = read_version(&changed(VERSION, "Arch", json!(name))).unwrap();
                let info = read_info(&changed(INFO, "Architecture", json!(name))).unwrap();
                assert_eq!((version.architecture.platform(), info.architecture.platform()), (platform, platform));
            }
        }
        for name in ["arm", "armv7l", "386", "i686", "riscv64", "ppc64le", "s390x", "ARM64", ""] {
            let refused = Unusable::Architecture(name.into());
            assert_eq!(read_version(&changed(VERSION, "Arch", json!(name))), Err(refused.clone()));
            assert_eq!(read_info(&changed(INFO, "Architecture", json!(name))), Err(refused));
        }
    }

    #[test]
    fn an_engine_with_windows_containers_is_refused_for_that() {
        // Such an engine has other fields too, and no Linux limits.
        let info = br#"{"OSType":"windows","Architecture":"x86_64","NCPU":8,"MemTotal":1}"#;
        assert_eq!(read_info(info), Err(Unusable::System("windows".into())));
        assert_eq!(read_version(&changed(VERSION, "Os", json!("windows"))), Err(Unusable::System("windows".into())));
    }

    /// Experiment E6 and the rootless documentation.
    #[test]
    fn reads_what_an_engine_cannot_do() {
        let abilities = |field, value| read_info(&changed(INFO, field, value)).unwrap().abilities;
        assert!(!abilities("MemoryLimit", json!(false)).memory);
        assert!(!abilities("SwapLimit", json!(false)).swap);
        assert!(!abilities("CpuCfsPeriod", json!(false)).cpu);
        assert!(!abilities("CpuCfsQuota", json!(false)).cpu);
        let rootless = |options| read_info(&changed(INFO, "SecurityOptions", options)).unwrap().rootless;
        assert!(rootless(json!(["name=seccomp,profile=builtin", "name=rootless", "name=cgroupns"])));
        assert!(!rootless(json!(["name=rootlesskit", "rootless", 5])));
        assert!(!rootless(json!([])));
        assert!(!rootless(json!(null)));
        for (system, expected) in [(json!("Docker Desktop"), true), (json!("Ubuntu 24.04.4 LTS"), false), (json!(null), false)] {
            assert_eq!(read_info(&changed(INFO, "OperatingSystem", system)).unwrap().is_docker_desktop, expected);
        }
    }

    /// Docker 29.1.3 with `userns-remap` has both in its answer.
    #[test]
    fn an_engine_that_maps_users_tells_whom_it_maps_root_to() {
        let owner = |folder: Value| {
            let mut answer: Value = serde_json::from_str(INFO).unwrap();
            answer["SecurityOptions"] = json!(["name=seccomp,profile=builtin", "name=userns", "name=cgroupns"]);
            answer["DockerRootDir"] = folder;
            read_info(answer.to_string().as_bytes()).unwrap().root_owner
        };
        assert_eq!(owner(json!("/var/lib/docker/100000.200000")), Some((100_000, 200_000)));
        for folder in ["", "/var/lib/docker", "/1.2/docker", "/a/1.x", "/a/-1.1", "/a/1.2.3", "/a/1.4294967296"] {
            assert_eq!(owner(json!(folder)), None, "{folder}");
        }
        assert_eq!(owner(json!(null)), None);
        // The folder of an engine that maps nobody can have any name.
        assert_eq!(read_info(&changed(INFO, "DockerRootDir", json!("/a/5.6"))).unwrap().root_owner, Some((0, 0)));
    }

    #[test]
    fn an_older_engine_says_nothing_of_its_firewall() {
        assert_eq!(read_info(&without(INFO, "FirewallBackend")).unwrap().firewall, None);
        assert_eq!(read_info(&changed(INFO, "FirewallBackend", json!(null))).unwrap().firewall, None);
        assert!(!read_info(&without(INFO, "SecurityOptions")).unwrap().rootless);
        // The time of a reload is a change that has to be seen.
        let reloaded = |time| {
            let backend = json!({"Driver": "iptables+firewalld", "Info": [["ReloadedAt", time]]});
            read_info(&changed(INFO, "FirewallBackend", backend)).unwrap().firewall
        };
        assert_ne!(reloaded("2026-12-23T00:00:00Z"), reloaded("2026-12-23T00:00:01Z"));
    }

    #[test]
    fn names_the_field_that_cannot_be_read() {
        for field in ["OSType", "Architecture", "MemoryLimit", "SwapLimit", "CpuCfsPeriod", "CpuCfsQuota", "NCPU", "MemTotal"] {
            let refused = Err(Unusable::Field("/info", field));
            assert_eq!(read_info(&without(INFO, field)), refused);
            assert_eq!(read_info(&changed(INFO, field, json!([]))), refused);
            assert_eq!(read_info(&changed(INFO, field, json!(null))), refused);
        }
        for field in ["Os", "Arch", "Version"] {
            assert_eq!(read_version(&without(VERSION, field)), Err(Unusable::Field("/version", field)));
            assert_eq!(read_version(&changed(VERSION, field, json!(1))), Err(Unusable::Field("/version", field)));
        }
        for number in [json!(0), json!(-1), json!(2.5), json!("2"), json!(1e30)] {
            for field in ["NCPU", "MemTotal"] {
                assert_eq!(read_info(&changed(INFO, field, number.clone())), Err(Unusable::Field("/info", field)));
            }
        }
        assert_eq!(read_info(&changed(INFO, "NCPU", json!(1u64 << 32))), Err(Unusable::Field("/info", "NCPU")));
        assert_eq!(read_info(&changed(INFO, "MemTotal", json!(u64::MAX))).unwrap().total_memory_bytes, u64::MAX);
        for version in ["", "29 1", "29\u{1b}[2J", "ä", &"9".repeat(129)] {
            assert_eq!(read_version(&changed(VERSION, "Version", json!(version))), Err(Unusable::Field("/version", "Version")));
        }
    }

    #[test]
    fn what_is_no_answer_or_too_long_is_refused_whole() {
        let deep = "[".repeat(100_000);
        for bad in ["", "null", "[]", "5", "{", "{}x", "<html>", "\u{feff}{}", &deep, &format!(r#"{{"a":{deep}"#)] {
            assert_eq!(read_info(bad.as_bytes()), Err(Unusable::Answer("/info")));
            assert_eq!(read_version(bad.as_bytes()), Err(Unusable::Answer("/version")));
        }
        assert_eq!(read_info(b"{\"OSType\":\"\xff\"}"), Err(Unusable::Answer("/info")));
        let mut longest = INFO.as_bytes().to_vec();
        longest.resize(ANSWER_MAX, b' ');
        assert!(read_info(&longest).is_ok());
        longest.push(b' ');
        assert_eq!(read_info(&longest), Err(Unusable::Answer("/info")));
        let backend = json!({"Driver": "x".repeat(FIREWALL_MAX)});
        assert_eq!(read_info(&changed(INFO, "FirewallBackend", backend)), Err(Unusable::Field("/info", "FirewallBackend")));
    }

    /// Also: no mutation makes it panic, and a message stays one short line.
    #[test]
    fn a_message_holds_little_and_only_printable_text_of_an_engine() {
        let hostile = "\u{1b}]0;x\u{7}\n".repeat(1000);
        let refused = read_version(&changed(VERSION, "Arch", json!(hostile))).unwrap_err();
        assert!(matches!(&refused, Unusable::Architecture(text) if text.len() == 32));
        let mut random = Random(20261223);
        let mut read = [0, 0];
        for _ in 0..50_000 {
            let results = [
                read_info(&random.mutate(INFO.as_bytes())).map(|_| ()),
                read_version(&random.mutate(VERSION.as_bytes())).map(|_| ()),
            ];
            for (index, result) in results.into_iter().enumerate() {
                match result {
                    Ok(()) => read[index] += 1,
                    Err(refused) => {
                        let message = refused.to_string();
                        assert!(message.len() < 200 && !message.chars().any(char::is_control), "{message:?}");
                    }
                }
            }
        }
        assert!(read.iter().all(|read| (1000..49_000).contains(read)), "{read:?}");
    }
}
