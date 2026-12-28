//! What Windows says of its memory and its WSL distributions, and the way from a
//! service to the engine in one (requirements 15.2 to 15.12, design 17.7). Runs
//! `wsl.exe`, whose output `platform::wsl_parse` reads.
//!
//! Only `pick`, `path` and what `docker` returns run something in a
//! distribution, which starts one that is off. Everything else looks: `wsl.exe
//! --list` starts none and keeps none on. A question without an answer is an
//! `Err`, never "off": who takes a distribution for off forgets what runs there.
use super::{
    policy::{
        engine::{Address, Choice, NoEngine, choose, local_address},
        system::System,
    },
    store::Place,
    transport,
};
use crate::{
    docker_build::{DOCKER_SETTINGS, Secret},
    model::{Failure, Result},
    platform::{
        self, Platform,
        wsl_parse::{self, Distro, decode, exit_failure},
    },
    private_files,
};
use std::{
    ffi::OsString,
    path::Path,
    process::Output,
    time::Duration,
};

/// For a list. WSL answers at once; when its service has to start, in seconds.
pub const LOOK: Duration = Duration::from_secs(10);
/// For a command in a distribution, which may have to start for it.
const RUN: Duration = Duration::from_secs(60);
/// `WSL_E_...` is no failure of this one: without a distribution, or with none
/// that is on, it prints nothing.
const RUNNING: &[&str] = &["--list", "--running", "--quiet"];

/// The one that this process runs on.
#[derive(Clone, Default)]
pub struct Windows {
    #[cfg(test)]
    pub instead: Option<std::sync::Arc<Fake>>,
}
/// Another one, for the tests.
#[cfg(test)]
pub struct Fake {
    pub available_bytes: std::sync::Mutex<Option<u64>>,
    pub wsl: Box<Wsl>,
}
/// What `wsl.exe` prints; `Err`: when it ends with 1.
#[cfg(test)]
type Wsl = dyn Fn(&[&str]) -> std::result::Result<String, String> + Send + Sync;

/// An engine for `image.profile`.
#[derive(Debug, PartialEq, Eq)]
pub struct Picked {
    pub place: Place,
    /// The distribution was off, so that its engine may not listen yet.
    pub was_off: bool,
}

impl Windows {
    /// Physical memory that a program can have now. `None`: unknown, which no
    /// caller may take for enough.
    pub fn available_bytes(&self) -> Option<u64> {
        #[cfg(test)]
        if let Some(fake) = &self.instead {
            return *fake.available_bytes.lock().unwrap();
        }
        available_bytes()
    }
    /// All that are installed.
    pub async fn distributions(&self) -> Result<Vec<Distro>> {
        wsl_parse::list(|arguments| self.output(arguments, LOOK), exit_failure).await
    }
    /// Whether this distribution is on. False also for one that is gone.
    pub async fn is_running(&self, distribution: &str) -> Result<bool> {
        let output = self.output(RUNNING, LOOK).await?;
        if !output.status.success() {
            return Err(exit_failure(RUNNING, &output));
        }
        let names = decode(&output.stdout)?;
        Ok(names.lines().any(|name| name.trim_matches(['\r', '\0', ' ']).eq_ignore_ascii_case(distribution)))
    }
    /// Whether one is installed that has this name, for when `distributions` fails:
    /// WSL can know the names all the same. False also without WSL.
    pub async fn has(&self, name: &str) -> Result<bool> {
        let names = match self.output(wsl_parse::LIST_QUIET, LOOK).await {
            Err(failure) if failure.code == "platformUnavailable" => return Ok(false),
            output => output?,
        };
        Ok(names.status.success()
            && decode(&names.stdout)?.lines().any(|found| found.trim_matches(['\r', '\0', ' ']).eq_ignore_ascii_case(name)))
    }
    /// Whether the distribution of this place is no longer installed, and with
    /// it everything that was in its engine (requirement 15.11).
    pub async fn is_gone(&self, place: &Place) -> Result<bool> {
        let Place::Wsl { distribution, .. } = place else { return Ok(false) };
        Ok(namesake(distribution, &self.distributions().await?).is_none())
    }

    /// The engine that a definition means. For one in a distribution the socket
    /// is that of the context that `docker` uses there now; the record of the
    /// service keeps it, whatever is chosen there later. `may_start`: a
    /// distribution that is off is started for the question, and otherwise that is
    /// `dockerUnreachable`. `remarks`: what the user has to hear of the choice, also
    /// after a failure and when this is dropped.
    pub async fn pick(&self, profile: &str, may_start: bool, remarks: &mut Vec<String>) -> Result<Picked> {
        if profile == "default" {
            let place = here(std::env::var_os("DOCKER_HOST").as_deref())?;
            // WSL need not be there for this engine.
            let hidden = self.distributions().await.unwrap_or_default();
            remarks.extend(namesake(profile, &hidden).map(|hidden| {
                format!("image.profile default is the Docker Engine of Windows; the distribution {} cannot be chosen by its name", hidden.name)
            }));
            return Ok(Picked { place, was_off: false });
        }
        let distributions = self.distributions().await?;
        let versions: Vec<_> = distributions.iter().map(|found| (found.name.as_str(), found.version)).collect();
        let distribution = match choose(profile, &versions) {
            Ok(Choice::Distribution(name)) => name.to_owned(),
            Ok(Choice::Host { .. }) | Err(NoEngine::Unknown) => return Err(not_valid(NoEngine::Unknown)),
            Err(reason) => return Err(not_valid(reason)),
        };
        let was_off = !self.is_running(&distribution).await?;
        if was_off && !may_start {
            let why = format!("the distribution {distribution} is off, and nothing may start it for this; to start it: vm start --profile {distribution}");
            return Err(Failure::new("dockerUnreachable", why));
        }
        // Before the first command there: a cancel can end this in the middle.
        remarks.extend(was_off.then(|| was_started(&distribution)));
        let failed = |why: String| {
            Failure::new("dockerUnreachable", format!("cannot use the Docker Engine of the distribution {distribution}: {why}"))
        };
        let output = self.inside(&distribution, &["docker", "context", "inspect", "--format", "{{.Endpoints.docker.Host}}"]);
        let output = output.await.map_err(|failure| failed(failure.message))?;
        if !output.status.success() {
            return Err(failed(transport::no_answer(&output.stdout, &output.stderr).to_string()));
        }
        let endpoint = decode(&output.stdout)?;
        let socket = match local_address(System::Linux, endpoint.trim()) {
            Ok(Address::Unix(socket)) => socket,
            Ok(Address::Pipe(_)) => return Err(failed("its address is no Unix socket".into())),
            Err(reason) => return Err(failed(reason.to_string())),
        };
        // What all distributions share is there, and the usual path can be a link to
        // it.
        let is_shared = |path: &str| path.starts_with("/mnt/wsl/");
        let mut leads_to = socket.clone();
        if !is_shared(&socket) {
            let output = self.inside(&distribution, &["readlink", "-f", &socket]).await;
            let output = output.map_err(|failure| failed(failure.message))?;
            leads_to = decode(&output.stdout).ok().filter(|path| output.status.success() && path.starts_with('/')).ok_or_else(|| {
                failed(format!("it cannot tell where its socket {socket} leads to; try again when the engine is on"))
            })?;
        }
        if is_shared(&leads_to) {
            let refused = not_its_own(&distribution);
            let own = "its dockerd needs another socket outside /mnt/wsl, which all distributions share, and docker there a context for that one";
            let message = format!("{}; when the engine is in {distribution} all the same, {own}", refused.message);
            return Err(Failure { message, ..refused });
        }
        Ok(Picked { place: Place::Wsl { distribution, socket }, was_off })
    }
    /// The distribution that has the name of this service too. No answer until
    /// `until` is nobody's failure here.
    pub async fn beside(&self, service: &str, until: tokio::time::Instant) -> Option<Distro> {
        let distributions = tokio::time::timeout_at(until, self.distributions()).await.ok()?.ok()?;
        namesake(service, &distributions).cloned()
    }

    /// Where the distribution has a file or a folder of Windows, once it was seen
    /// that a build can read it there (requirement 15.10). Which folder a drive
    /// is in, and whether it is there at all, is a setting of each distribution.
    pub async fn path(&self, distribution: &str, path: &Path) -> Result<String> {
        let refused = |why: String| {
            let path = plain(path).unwrap_or_default();
            Failure::new("invalidRequest", format!("the distribution {distribution} cannot read {path}: {why}"))
        };
        let found = converted(distribution, path);
        // The files of a test are on this computer.
        #[cfg(all(test, unix))]
        let found = match path.to_str().filter(|path| path.starts_with('/')) {
            Some(path) => Ok(Converted::Drive(path.into())),
            None => found,
        };
        let inside = match found.map_err(refused)? {
            Converted::Inside(path) => path,
            Converted::Drive(path) => {
                let output = self.inside(distribution, &["wslpath", "-a", "-u", &path]).await?;
                if !output.status.success() {
                    return Err(refused("the drive is not mounted there".into()));
                }
                decode(&output.stdout)?.trim_end_matches(['\r', '\n']).to_owned()
            }
        };
        if !inside.starts_with('/') || inside.contains(['\n', '\0']) {
            return Err(refused("WSL gives no path for it".into()));
        }
        // A folder is read only with both.
        let wanted: &[&str] = if path.is_dir() { &["-r", "-x"] } else { &["-r"] };
        for what in wanted {
            if !self.inside(distribution, &["test", what, &inside]).await?.status.success() {
                return Err(refused(format!("it is not readable as {inside}")));
            }
        }
        Ok(inside)
    }

    async fn inside(&self, distribution: &str, command: &[&str]) -> Result<Output> {
        let arguments: Vec<_> = ["--distribution", distribution, "--exec"].iter().chain(command).copied().collect();
        self.output(&arguments, RUN).await
    }
    /// Of `wsl.exe` with these arguments, whatever it ended with.
    async fn output(&self, arguments: &[&str], within: Duration) -> Result<Output> {
        #[cfg(test)]
        if let Some(fake) = &self.instead {
            let (code, text) = match (fake.wsl)(arguments) {
                Ok(text) => (0, text),
                Err(text) => (1, text),
            };
            #[cfg(unix)]
            let status = std::os::unix::process::ExitStatusExt::from_raw(code << 8);
            #[cfg(windows)]
            let status = std::os::windows::process::ExitStatusExt::from_raw(code);
            return Ok(Output { status, stdout: text.into_bytes(), stderr: Vec::new() });
        }
        run(arguments, within).await
    }
}
#[cfg(windows)]
async fn run(arguments: &[&str], within: Duration) -> Result<Output> {
    platform::windows::output(arguments, tokio::time::Instant::now() + within, None).await
}
#[cfg(not(windows))]
async fn run(_: &[&str], _: Duration) -> Result<Output> {
    Err(wsl_parse::unavailable("this system has no WSL".into()))
}
#[cfg(windows)]
fn available_bytes() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: a structure of the size that it says it has.
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(status.ullAvailPhys)
}
#[cfg(not(windows))]
fn available_bytes() -> Option<u64> {
    None
}
fn not_valid(reason: NoEngine) -> Failure {
    Failure::new("configurationInvalid", reason)
}
/// The engine of Windows itself.
fn here(docker_host: Option<&std::ffi::OsStr>) -> Result<Place> {
    let endpoint = platform::host_endpoint(Platform::Wsl, docker_host)?;
    match local_address(System::Windows, &endpoint).map_err(|reason| Failure::new("operationFailed", reason))? {
        Address::Pipe(name) => Ok(Place::Pipe(name)),
        Address::Unix(_) => Err(Failure::new("operationFailed", "the address of the Docker Engine is no named pipe")),
    }
}

/// A service whose distribution is off or gone counts as stopped or gone with it
/// (requirement 15.11), so the engine must be the distribution's own.
pub fn not_its_own(distribution: &str) -> Failure {
    Failure::new(
        "configurationInvalid",
        format!(
            "the Docker Engine that the distribution {distribution} uses is not its own and goes on without it; use image.profile default for Docker Desktop, or the name of the distribution that the engine is in"
        ),
    )
}
/// For the user, who sees it on from now on.
pub fn was_started(distribution: &str) -> String {
    format!("the distribution {distribution} was off and was started")
}
/// The distribution that has the name of a service, as WSL compares names.
pub fn namesake<'a>(service: &str, distributions: &'a [Distro]) -> Option<&'a Distro> {
    distributions.iter().find(|found| found.name.eq_ignore_ascii_case(service))
}
/// Requirement 15.4, for a service that is not registered yet.
pub fn name_is_free(service: &str, distributions: &[Distro]) -> Result<()> {
    match namesake(service, distributions) {
        Some(found) => Err(is_taken(&found.name)),
        None => Ok(()),
    }
}
pub fn is_taken(distribution: &str) -> Failure {
    Failure::new("conflict", format!("a WSL distribution is named {distribution}; a service needs a name of its own"))
}
/// The same for one that was registered before the distribution was installed.
pub fn beside(distribution: &Distro) -> String {
    format!(
        "a WSL distribution is named {0} too; in hamn vm commands this name means the service, and the distribution needs wsl.exe, for example: wsl --terminate {0}",
        distribution.name
    )
}
/// The same once the service is deleted.
pub fn after(distribution: &Distro) -> String {
    format!(
        "a WSL distribution is named {0} too, and nothing was done to it; without the service this name means it in hamn vm commands",
        distribution.name
    )
}

/// What `wsl.exe` needs before the arguments of `docker` in this distribution, to
/// set for it there what `docker_build::Cli` sets here; `endpoint` as DOCKER_HOST
/// has it.
pub fn docker(distribution: &str, endpoint: &str) -> Vec<String> {
    let mut before = vec!["--distribution", distribution, "--exec", "env"];
    // The profile of the user is not read for a command, but `WSLENV` can hand
    // over a variable of Windows.
    before.extend(DOCKER_SETTINGS.iter().flat_map(|name| ["-u", name]));
    let host = format!("DOCKER_HOST={endpoint}");
    before.extend(["BUILDX_GIT_INFO=0", "BUILDX_GIT_LABELS=0", &host, "docker"]);
    before.into_iter().map(str::to_owned).collect()
}
/// Writes each value into a file of `folder`, which only this user can read, and
/// gives the path that the distribution has for it. A command line can be read by
/// others, and `WSLENV` hands a variable to every process of the distribution
/// that is started with it. The folder must not be that of a service, and its
/// owner removes it with the values after the build, also after a failure here.
pub async fn secrets(
    windows: &Windows,
    distribution: &str,
    folder: &Path,
    secrets: &[(String, OsString)],
) -> Result<Vec<(String, Secret)>> {
    let mut files = Vec::new();
    for (index, (name, value)) in secrets.iter().enumerate() {
        let file = folder.join(format!("secret-{index}"));
        let value = value.to_str().ok_or_else(|| Failure::new("invalidRequest", format!("the secret {name} is no text")))?;
        private_files::replace(&file, value.as_bytes())
            .map_err(|error| Failure::new("operationFailed", format!("cannot hand over the secret {name}: {error}")))?;
        let inside = windows.path(distribution, &file).await?;
        // buildx reads the argument as a line of CSV.
        if inside.contains([',', '"']) {
            return Err(Failure::new("invalidRequest", "the folder for temporary files has a comma or a quote in its path"));
        }
        files.push((name.clone(), Secret::File(inside)));
    }
    Ok(files)
}

#[derive(Debug, PartialEq, Eq)]
enum Converted {
    /// In the file system of this distribution.
    Inside(String),
    /// On a drive of Windows; `wslpath` knows where the distribution has it.
    Drive(String),
}
/// Decides by the text of an absolute path of Windows.
fn converted(distribution: &str, path: &Path) -> std::result::Result<Converted, String> {
    let path = plain(path).ok_or("its path is no text")?;
    let Some(share) = path.strip_prefix(r"\\") else {
        return if path.as_bytes().get(1) == Some(&b':') && path.as_bytes().get(2) == Some(&b'\\') {
            Ok(Converted::Drive(path))
        } else {
            Err("its path is not that of a drive".into())
        };
    };
    let mut parts = share.splitn(3, '\\');
    let (server, name, rest) = (parts.next(), parts.next(), parts.next());
    let is_wsl = server.is_some_and(|server| ["wsl.localhost", "wsl$"].iter().any(|wsl| server.eq_ignore_ascii_case(wsl)));
    match name {
        Some(name) if is_wsl && name.eq_ignore_ascii_case(distribution) => {
            Ok(Converted::Inside(format!("/{}", rest.unwrap_or_default().replace('\\', "/"))))
        }
        Some(name) if is_wsl => Err(format!("it is in the distribution {name}")),
        _ => Err("it is on another computer".into()),
    }
}
/// Without the `\\?\` of a resolved path, which neither `wslpath` nor Docker
/// takes. `None`: no Unicode, or a path of no other form.
pub fn plain(path: &Path) -> Option<String> {
    let text = path.to_str()?;
    let Some(rest) = text.strip_prefix(r"\\?\") else { return Some(text.to_owned()) };
    if let Some(share) = rest.strip_prefix(r"UNC\") {
        return Some(format!(r"\\{share}"));
    }
    (rest.as_bytes().get(1) == Some(&b':')).then(|| rest.to_owned())
}

#[cfg(test)]
#[path = "wsl_tests.rs"]
pub mod tests;
