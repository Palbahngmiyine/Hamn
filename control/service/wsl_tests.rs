use super::*;
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

/// A Windows with `wsl.exe`: a command in a distribution turns that on.
pub struct Installed {
    on: Mutex<BTreeSet<String>>,
    all: Mutex<Vec<(String, u8)>>,
    /// What a command in a distribution prints, by its first words.
    replies: Mutex<Vec<(String, std::result::Result<String, String>)>>,
    pub asked: Mutex<Vec<String>>,
    broken: Mutex<bool>,
}
impl Installed {
    /// Names with their versions; all are off. 4 GiB are available.
    pub fn new(all: &[(&str, u8)]) -> (Arc<Self>, Windows) {
        let installed = Arc::new(Self {
            on: Mutex::default(),
            all: Mutex::new(all.iter().map(|(name, version)| (name.to_string(), *version)).collect()),
            replies: Mutex::default(),
            asked: Mutex::default(),
            broken: Mutex::default(),
        });
        let wsl = installed.clone();
        let fake = Fake {
            available_bytes: Mutex::new(Some(4 << 30)),
            wsl: Box::new(move |arguments| wsl.answer(arguments)),
        };
        (installed, Windows { instead: Some(Arc::new(fake)) })
    }
    pub fn turn(&self, name: &str, on: bool) {
        let mut all = self.on.lock().unwrap();
        if on { all.insert(name.into()) } else { all.remove(name) };
    }
    pub fn remove(&self, name: &str) {
        self.turn(name, false);
        self.all.lock().unwrap().retain(|(known, _)| known != name);
    }
    /// It is off.
    pub fn install(&self, name: &str) {
        self.all.lock().unwrap().push((name.into(), 2));
    }
    /// `wsl.exe` fails from now on.
    pub fn fails(&self, does: bool) {
        *self.broken.lock().unwrap() = does;
    }
    pub fn says(&self, command: &str, reply: std::result::Result<&str, &str>) {
        self.replies.lock().unwrap().insert(0, (command.into(), reply.map(str::to_owned).map_err(str::to_owned)));
    }
    fn answer(&self, arguments: &[&str]) -> std::result::Result<String, String> {
        self.asked.lock().unwrap().push(arguments.join(" "));
        if *self.broken.lock().unwrap() {
            return Err("Error code: Wsl/0x80070422\r\n".into());
        }
        let all = self.all.lock().unwrap().clone();
        let mut on = self.on.lock().unwrap();
        if arguments == RUNNING {
            return Ok(on.iter().map(|name| format!("{name}\r\n")).collect());
        }
        if arguments == wsl_parse::LIST_VERBOSE {
            let rows = all.iter().map(|(name, version)| {
                format!("  {name}  {}  {version}\r\n", if on.contains(name) { "Running" } else { "Stopped" })
            });
            return if all.is_empty() { Err("none".into()) } else { Ok(["  NAME STATE VERSION\r\n".into()].into_iter().chain(rows).collect()) };
        }
        if arguments == wsl_parse::LIST_QUIET {
            return Ok(all.iter().map(|(name, _)| format!("{name}\r\n")).collect());
        }
        let ["--distribution", name, "--exec", command @ ..] = arguments else { panic!("{arguments:?}") };
        if !all.iter().any(|(known, _)| known == name) {
            return Err("Error code: Wsl/Service/WSL_E_DISTRO_NOT_FOUND\r\n".into());
        }
        on.insert(name.to_string());
        let command = command.join(" ");
        let replies = self.replies.lock().unwrap();
        if let Some((_, reply)) = replies.iter().find(|(begins, _)| command.starts_with(begins.as_str())) {
            return reply.clone();
        }
        // Those of this computer are at the same place there.
        match command.strip_prefix("wslpath -a -u ") {
            Some(path) if path.starts_with('/') => Ok(format!("{path}\n")),
            _ if command.starts_with("test ") => Ok(String::new()),
            _ => Ok(format!("{}\n", command.strip_prefix("readlink -f ").unwrap_or_else(|| panic!("{command}")))),
        }
    }
}
const CONTEXT: &str = "docker context inspect --format {{.Endpoints.docker.Host}}";
fn ubuntu() -> (Arc<Installed>, Windows) {
    let (installed, windows) = Installed::new(&[("Ubuntu-24.04", 2), ("Old", 1), ("default", 2)]);
    installed.says(CONTEXT, Ok("unix:///run/user/1000/docker.sock\n"));
    (installed, windows)
}
fn place(socket: &str) -> Place {
    Place::Wsl { distribution: "Ubuntu-24.04".into(), socket: socket.into() }
}

/// Requirement 15.11: off, gone and unknown are three answers.
#[tokio::test]
async fn off_is_told_from_gone_and_from_unknown() {
    let (installed, windows) = ubuntu();
    let state = async || (windows.is_running("ubuntu-24.04").await.unwrap(), windows.is_gone(&place("/a")).await.unwrap());
    assert_eq!(state().await, (false, false));
    installed.turn("Ubuntu-24.04", true);
    assert_eq!(state().await, (true, false));
    assert!(!windows.is_running("Ubuntu-24").await.unwrap(), "a part of a name is no name");
    installed.remove("Ubuntu-24.04");
    assert_eq!(state().await, (false, true));
    for name in ["Old", "default"] {
        installed.remove(name);
    }
    assert_eq!(state().await, (false, true), "the last one is gone too");
    assert!(!windows.is_gone(&Place::Pipe("docker_engine".into())).await.unwrap());
    installed.fails(true);
    assert_eq!(windows.is_running("Ubuntu-24.04").await.unwrap_err().code, "platformUnavailable");
    windows.is_gone(&place("/a")).await.unwrap_err();
    assert!(installed.asked.lock().unwrap().iter().all(|asked| asked.starts_with("--list")), "nothing was started");
}

/// Requirement 15.2.
#[tokio::test]
async fn an_engine_is_picked_by_the_name_of_its_distribution() {
    let (installed, windows) = ubuntu();
    let remarks = &mut Vec::new();
    let refused = windows.pick("ubuntu-24.04", false, remarks).await.unwrap_err();
    assert_eq!((refused.code.as_str(), remarks.len()), ("dockerUnreachable", 0));
    assert!(!windows.is_running("Ubuntu-24.04").await.unwrap());
    let picked = windows.pick("ubuntu-24.04", true, remarks).await.unwrap();
    assert_eq!(picked.place, place("/run/user/1000/docker.sock"));
    let started = ["the distribution Ubuntu-24.04 was off and was started"];
    assert!(picked.was_off && *remarks == started, "{remarks:?}");
    assert!(!windows.pick("Ubuntu-24.04", false, remarks).await.unwrap().was_off);
    for (name, words) in [("Debian", "must be default or"), ("Old", "WSL 1"), ("Default", "must be default or")] {
        let refused = windows.pick(name, true, remarks).await.unwrap_err();
        assert_eq!(refused.code, "configurationInvalid", "{name}");
        assert!(refused.message.contains(words), "{}", refused.message);
    }
    // Every other address leads out of the distribution.
    for address in ["tcp://10.0.0.1:2375", "ssh://host", "", "unix://relative"] {
        installed.says(CONTEXT, Ok(address));
        assert_eq!(windows.pick("Ubuntu-24.04", true, remarks).await.unwrap_err().code, "dockerUnreachable", "{address:?}");
    }
    installed.says(CONTEXT, Err("execvpe(docker) failed: No such file or directory"));
    let refused = windows.pick("Ubuntu-24.04", true, remarks).await.unwrap_err();
    assert!(refused.message.contains("no docker command"), "{}", refused.message);
    assert_eq!(*remarks, started, "it was on since");
    installed.turn("Ubuntu-24.04", false);
    remarks.clear();
    windows.pick("Ubuntu-24.04", true, remarks).await.unwrap_err();
    assert_eq!(*remarks, started, "also with a failure");
}
/// One that goes on without the distribution would run what counts as stopped.
#[tokio::test]
async fn an_engine_that_distributions_share_is_not_picked_by_one_of_them() {
    let (installed, windows) = ubuntu();
    let refused = async || windows.pick("Ubuntu-24.04", true, &mut Vec::new()).await.unwrap_err();
    installed.says("readlink -f /run/user/1000/docker.sock", Ok("/mnt/wsl/shared/docker.sock\n"));
    let by_link = refused().await;
    assert_eq!(by_link.code, "configurationInvalid");
    assert!(by_link.message.contains("use image.profile default for Docker Desktop"), "{}", by_link.message);
    // The dockerd of the distribution itself can have its socket there.
    assert!(by_link.message.contains("another socket outside /mnt/wsl"), "{}", by_link.message);
    installed.says(CONTEXT, Ok("unix:///mnt/wsl/shared/docker.sock\n"));
    installed.says("readlink", Err("readlink: not found"));
    assert_eq!(refused().await.message, by_link.message);
    // It can be a link to there, and nobody knows.
    installed.says(CONTEXT, Ok("unix:///run/docker.sock\n"));
    for answer in [Err("readlink: not found"), Ok(""), Ok("\n")] {
        installed.says("readlink", answer);
        let unknown = refused().await;
        assert_eq!(unknown.code, "dockerUnreachable", "{answer:?}");
        assert!(unknown.message.contains("where its socket /run/docker.sock leads to"), "{}", unknown.message);
    }
}

#[tokio::test]
async fn the_engine_of_windows_needs_no_wsl() {
    let (installed, windows) = ubuntu();
    let mut remarks = Vec::new();
    let picked = windows.pick("default", true, &mut remarks).await.unwrap();
    assert!(remarks[0].contains("the distribution default cannot be chosen"), "{remarks:?}");
    installed.fails(true);
    remarks.clear();
    assert_eq!(windows.pick("default", true, &mut remarks).await.unwrap(), picked);
    assert!(!picked.was_off && remarks.is_empty(), "{remarks:?}");
    let of = |address: &str| here(Some(address.as_ref())).map_err(|failure| failure.code);
    assert_eq!(here(None).unwrap(), Place::Pipe("docker_engine".into()));
    assert_eq!(of("npipe:////./pipe/other").unwrap(), Place::Pipe("other".into()));
    for elsewhere in ["tcp://127.0.0.1:2375", "npipe:////server/pipe/a", "unix:///run/docker.sock"] {
        assert_eq!(of(elsewhere).unwrap_err(), "operationFailed", "{elsewhere}");
    }
}

/// Requirement 15.4: WSL ignores the case of a name.
#[test]
fn a_name_is_free_only_without_a_distribution_of_it() {
    let distributions = wsl_parse::parse_list_verbose("  NAME STATE VERSION\r\n* Web Running 1\r\n").unwrap();
    for name in ["web", "WEB"] {
        assert_eq!(name_is_free(name, &distributions).unwrap_err().code, "conflict", "{name}");
    }
    assert!(name_is_free("web2", &distributions).is_ok() && name_is_free("web", &[]).is_ok());
    let beside = beside(namesake("web", &distributions).unwrap());
    assert!(beside.contains("means the service") && beside.contains("wsl --terminate Web"), "{beside}");
}

/// Requirement 15.10.
#[test]
fn a_path_is_converted_by_its_form() {
    let of = |path: &str| converted("Ubuntu", Path::new(path));
    let drive = |path: &str| Ok(Converted::Drive(path.into()));
    let inside = |path: &str| Ok(Converted::Inside(path.into()));
    assert_eq!(of(r"\\?\C:\Users\me\app"), drive(r"C:\Users\me\app"));
    assert_eq!(of(r"d:\a b"), drive(r"d:\a b"));
    for form in [r"\\wsl.localhost\Ubuntu\home\me", r"\\?\UNC\wsl.localhost\ubuntu\home\me", r"\\WSL$\Ubuntu\home\me"] {
        assert_eq!(of(form), inside("/home/me"), "{form}");
    }
    assert_eq!(of(r"\\wsl.localhost\Ubuntu"), inside("/"));
    for (other, why) in [
        (r"\\wsl.localhost\Debian\home\me", "in the distribution Debian"),
        (r"\\server\share\app", "another computer"),
        (r"\\?\UNC\server\share\app", "another computer"),
        (r"\\server", "another computer"),
        (r"relative\app", "not that of a drive"),
        (r"C:relative", "not that of a drive"),
        ("/Users/me/app", "not that of a drive"),
        (r"\\?\Volume{0}\app", "no text"),
    ] {
        assert!(of(other).unwrap_err().contains(why), "{other}: {:?}", of(other));
    }
}

#[tokio::test]
async fn a_path_that_the_distribution_cannot_read_is_refused_before_the_build() {
    let (installed, windows) = ubuntu();
    let path = Path::new(r"C:\Users\me\app");
    let read = async || windows.path("Ubuntu-24.04", path).await.map_err(|failure| failure.message);
    installed.says("test -r /win/c/Users/me/app", Ok(""));
    installed.says("wslpath -a -u C:\\Users\\me\\app", Ok("/win/c/Users/me/app\n"));
    assert_eq!(read().await.unwrap(), "/win/c/Users/me/app");
    installed.says("test -r /win/c/Users/me/app", Err(""));
    assert!(read().await.unwrap_err().contains("not readable as /win/c"));
    installed.says("wslpath", Err("wslpath: C:\\Users\\me\\app: Invalid argument"));
    assert!(read().await.unwrap_err().contains("not mounted"));
    installed.says("wslpath", Ok("\n"));
    assert!(read().await.unwrap_err().contains("no path"));
}

/// Requirement 15.10: no value in an argument.
#[tokio::test]
async fn a_secret_goes_into_a_file_and_not_into_an_argument() {
    let (installed, windows) = Installed::new(&[("Ubuntu", 2)]);
    let folder = std::env::temp_dir().join(format!("hamn-wsl-secret-{}", std::process::id()));
    std::fs::create_dir(&folder).unwrap();
    installed.says("wslpath", Ok("/mnt/c/Temp/private/secret-0\n"));
    let given = [("TOKEN".to_owned(), OsString::from("very secret"))];
    let made = secrets(&windows, "Ubuntu", &folder.join("private"), &given).await;
    installed.says("wslpath", Ok("/mnt/c/Temp, too/secret-0\n"));
    let comma = secrets(&windows, "Ubuntu", &folder.join("private"), &given).await;
    let written = std::fs::read(folder.join("private/secret-0")).unwrap();
    #[cfg(unix)]
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(folder.join("private/secret-0")).unwrap().permissions());
    std::fs::remove_dir_all(&folder).unwrap();
    assert_eq!(written, b"very secret");
    #[cfg(unix)]
    assert_eq!(mode & 0o777, 0o600);
    let made = made.unwrap_or_else(|failure| panic!("{}", failure.message));
    let [(name, Secret::File(path))] = &made[..] else { panic!("{}", made.len()) };
    assert_eq!((name.as_str(), path.as_str()), ("TOKEN", "/mnt/c/Temp/private/secret-0"));
    // buildx would read it as two members.
    assert!(comma.err().unwrap().message.contains("a comma or a quote"));
    assert!(!installed.asked.lock().unwrap().iter().any(|asked| asked.contains("very secret")));
}

#[test]
fn docker_in_a_distribution_gets_the_recorded_engine_and_no_shell() {
    let before = docker("Ubuntu 24.04", "unix:///run/docker.sock");
    assert_eq!(before[..4], ["--distribution", "Ubuntu 24.04", "--exec", "env"]);
    assert!(before.windows(2).any(|pair| pair == ["-u", "BUILDX_BUILDER"]), "{before:?}");
    assert_eq!(before[before.len() - 2..], ["DOCKER_HOST=unix:///run/docker.sock", "docker"]);
}

/// Hosted runners have no distribution, and `wsl.exe` says so or is missing:
/// either is an answer, and none of them is a distribution that is on.
#[cfg(windows)]
#[tokio::test]
async fn windows_tells_its_memory_and_that_a_distribution_is_not_on() {
    let windows = Windows::default();
    let available = windows.available_bytes().expect("Windows knows its memory");
    assert!((1 << 20..1 << 50).contains(&available), "{available}");
    assert!(!windows.is_running("hamn-has-no-such-distribution").await.unwrap_or(false));
}
