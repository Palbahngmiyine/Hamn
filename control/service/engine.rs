//! One Docker Engine: how to reach it, how long to wait for it, and what an
//! answer means. The only file that names bollard's client.
//!
//! - Requests use API version 1.44 (Docker 25) and nothing newer is needed.
//! - Every answer has at most `ANSWER_MAX` bytes, except the stream of `attach`
//!   and that of `archive`. A refusal of these has them too.
//! - It has 30 s from the first byte sent to the last read, `stop` its grace and
//!   20 s more, `archive` and `put_archive` 120 s; `attach` and `wait` have no
//!   limit after the head.
//!   What goes through `docker()` has the same limit of size, 120 s to the
//!   head of the answer, and none for the rest: its caller has to set one.
//! - Dropping a call closes its connection. The engine may still carry it out:
//!   whoever drops a change has to look by name afterwards.
//! - An empty name finds nothing. The engine is not asked: it would answer with
//!   a list.
use super::{
    policy::{
        engine::{Info, Unusable, Version, local_address, read_info, read_version},
        resources::{Limits, Reported},
        system::System,
    },
    store::Place,
    transport,
    wsl::{self, Windows},
};
use crate::{
    docker_build::{BUILT, Cli, LABEL},
    model::Failure,
};
use bollard::{
    Docker, body_full,
    errors::Error,
    models::{
        ContainerCreateBody, ContainerInspectResponse, ContainerStateStatusEnum, ContainerUpdateBody, EndpointIpamConfig,
        EndpointSettings, ImageConfig, ImageInspect, Ipam, NetworkConnectRequest, NetworkCreateRequest, RestartPolicy, RestartPolicyNameEnum,
        VolumeCreateRequest,
    },
    query_parameters::{
        ContainerArchiveInfoOptions, CreateContainerOptions, CreateImageOptions, DownloadFromContainerOptions, InspectContainerOptions,
        InspectNetworkOptions, ListContainersOptions, ListImagesOptions, ListNetworksOptions, RemoveContainerOptions, RemoveImageOptions,
        RemoveVolumeOptions, StartContainerOptions, StatsOptions, StopContainerOptions, TagImageOptions,
        UploadToContainerOptions, WaitContainerOptions,
    },
};
use futures_util::{StreamExt, TryStreamExt};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    fmt, io,
    net::Ipv4Addr,
    path::PathBuf,
    pin::{Pin, pin},
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::watch,
};
use tokio_util::task::TaskTracker;

/// Why a call has no answer to use. Each text names the engine; what the engine
/// itself said is in it, shortened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    /// No connection was made: nothing reached the engine.
    Unreached(String),
    /// 404.
    Missing(String),
    /// Another refusal; nothing was changed. Also an engine that cannot run
    /// services at all, with 400, its own answer to a version it does not have.
    Refused { status: u16, message: String },
    /// The connection ended or the time passed after a question went out, which
    /// changes nothing.
    Unanswered(String),
    /// The same of a change: it may have happened or may still happen.
    Unknown(String),
    /// An answer outside the API, or a name that holds something of another.
    Broken(String),
}
impl Fault {
    /// `dockerUnreachable`, `notFound`, `operationFailed`, `outcomeUnknown`,
    /// `invalidResponse`; the message names the call and the engine.
    pub fn failure(self, doing: &str) -> Failure {
        match self {
            Self::Unreached(text) => Failure::new("dockerUnreachable", format!("cannot {doing}: {text}")),
            Self::Unanswered(text) => Failure::new("operationFailed", format!("cannot {doing}: {text}")),
            Self::Missing(text) => Failure::new("notFound", format!("cannot {doing}: {text}")),
            Self::Refused { message, .. } => Failure::new("operationFailed", format!("cannot {doing}: {message}")),
            Self::Unknown(text) => {
                Failure::new("outcomeUnknown", format!("cannot tell whether this was done: {doing}: {text}"))
            }
            Self::Broken(text) => Failure::new("invalidResponse", format!("cannot {doing}: {text}")),
        }
    }
}
pub type Answer<T> = Result<T, Fault>;

/// Where a request goes. `Tcp` only for the fake engine.
#[derive(Clone, Debug)]
pub enum Reach {
    Place(Place),
    #[cfg(test)]
    Tcp(std::net::SocketAddr),
}
impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unix(path) => write!(f, "unix://{path}"),
            Self::Pipe(name) => write!(f, "npipe:////./pipe/{name}"),
            Self::Wsl { distribution, socket } => write!(f, "unix://{socket} in the distribution {distribution}"),
        }
    }
}
impl Place {
    /// `docker` for this engine, as a person types it before its arguments.
    pub fn docker(&self) -> String {
        match self {
            Self::Unix(_) | Self::Pipe(_) => "docker".into(),
            // The context there can lead elsewhere since.
            Self::Wsl { distribution, socket } => {
                let quote = if distribution.contains(' ') { "\"" } else { "" };
                format!("wsl -d {quote}{distribution}{quote} docker --host unix://{socket}")
            }
        }
    }
}
impl fmt::Display for Reach {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the Docker Engine at ")?;
        match self {
            Self::Place(place) => write!(f, "{place}"),
            #[cfg(test)]
            Self::Tcp(address) => write!(f, "{address}"),
        }
    }
}

/// From a recorded place to its engine. The fake engine replaces every place
/// here, below the check of the address, and nowhere else.
#[derive(Clone, Default)]
pub struct Engines {
    #[cfg(test)]
    pub instead: Option<std::net::SocketAddr>,
    /// Places that have a fake engine of their own.
    #[cfg(test)]
    pub besides: Vec<(Place, std::net::SocketAddr)>,
    /// Places whose engine a first connection would start. No systemd is asked.
    #[cfg(test)]
    pub waiting: Vec<Place>,
    /// In place of the Docker CLI. "" is none.
    #[cfg(test)]
    pub program: std::ffi::OsString,
    /// Tells which distributions are on. No engine on Linux needs it.
    pub windows: Windows,
}
impl Engines {
    /// Connects to nothing. Whether it is the recorded one is `wake::reach`'s.
    /// `recordInvalid`: no address of an engine on this computer (requirement
    /// 13.7), which a record gets only from outside.
    pub fn engine(&self, place: &Place) -> crate::model::Result<Engine> {
        let (system, address) = match place {
            Place::Unix(path) => (System::Linux, format!("unix://{path}")),
            Place::Pipe(name) => (System::Windows, format!("npipe:////./pipe/{name}")),
            Place::Wsl { socket, .. } => (System::Linux, format!("unix://{socket}")),
        };
        local_address(system, &address).map_err(|reason| Failure::new("recordInvalid", reason))?;
        #[cfg(test)]
        if let Some(address) =
            self.besides.iter().find(|(other, _)| other == place).map(|(_, address)| *address).or(self.instead)
        {
            let place = Some(place.clone());
            return Ok(Engine { program: self.program.clone(), place, ..Engine::new(Reach::Tcp(address))? });
        }
        let engine = Engine::new(Reach::Place(place.clone()))?;
        #[cfg(test)]
        let engine = Engine { program: self.program.clone(), ..engine };
        Ok(engine)
    }
    /// Whether nothing can run there, because the distribution is off or gone.
    /// `wsl.exe --list --running` tells it without starting one. Every other
    /// place: false at once.
    pub async fn is_off(&self, place: &Place) -> crate::model::Result<bool> {
        match place {
            Place::Unix(_) | Place::Pipe(_) => Ok(false),
            Place::Wsl { distribution, .. } => Ok(!self.windows.is_running(distribution).await?),
        }
    }
    /// Whether a mere question would start it: systemd holds its socket, as
    /// `docker.socket` does, and dockerd is off. Asked without that socket. It is
    /// not `is_off`: with live-restore its containers can run all the same.
    pub async fn would_start(&self, place: &Place) -> crate::model::Result<bool> {
        #[cfg(test)]
        if self.instead.is_some() {
            return Ok(self.waiting.contains(place));
        }
        match place {
            Place::Unix(path) => super::systemd::holds(std::path::Path::new(path)).await,
            Place::Pipe(_) | Place::Wsl { .. } => Ok(false),
        }
    }
}

#[derive(Clone)]
pub struct Engine {
    docker: Docker,
    reach: Reach,
    /// Where it was recorded, also when a fake engine is there. `None`: one of a
    /// test that has no place.
    pub place: Option<Place>,
    patience: Patience,
    /// What goes on in this engine when its caller is dropped. That of
    /// `wake::Context` for an engine from `wake::reach`.
    pub making: TaskTracker,
    #[cfg(test)]
    program: std::ffi::OsString,
}

/// How long a call may take, from its connection to the last byte of the answer.
#[derive(Clone, Copy)]
struct Patience {
    answer: Duration,
    /// After the grace of a `stop`: the kill, and the end of the container.
    kill: Duration,
    archive: Duration,
}
const PATIENCE: Patience =
    Patience { answer: Duration::from_secs(30), kill: Duration::from_secs(20), archive: Duration::from_secs(120) };

/// What a call wants. A change without a readable answer may have been made; a
/// question without one has only no answer.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Call {
    Read,
    Change,
}
impl Call {
    fn unanswered(self, text: String) -> Fault {
        match self {
            Self::Read => Fault::Unanswered(text),
            Self::Change => Fault::Unknown(text),
        }
    }
}

#[derive(Debug)]
pub struct Described {
    pub id: String,
    pub info: Info,
    pub version: Version,
    pub total_memory_bytes: u64,
}

#[derive(Clone, Debug)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    /// `running`, `paused` and `restarting` of the engine.
    pub running: bool,
    /// Also long ago. `false` only for one that the engine has made and never
    /// started.
    pub was_started: bool,
    pub exit_code: i64,
    pub out_of_memory: bool,
    pub error: String,
    pub limits: Reported,
    pub restarts: bool,
    pub image_id: String,
    pub user: String,
    pub network_mode: String,
    /// By name; the ID is empty until the first start.
    pub networks: BTreeMap<String, (String, Vec<Ipv4Addr>)>,
    pub extra_hosts: Vec<String>,
    /// Name and path in the container, those without a name of their own too.
    pub volumes: Vec<(String, String)>,
}
#[derive(Clone, Debug)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub labels: BTreeMap<String, String>,
    pub ipv6: bool,
    pub subnets: Vec<String>,
}

/// The streams of one container. `output` gives what it prints, without the
/// frames of Docker; one that ends in the middle is an error.
///
/// With an input, as a helper has it, `output` is standard output alone, and
/// `errors` has the first 4 KiB of standard error, printable: a sentence there
/// is not a part of the protocol. Without one, as for a service, `output` is
/// both in the order in which they came, and `errors` stays empty. Both fill
/// only while `output` is read.
///
/// Dropping both closes the attachment. `input.shutdown()` ends the
/// container's standard input; over a named pipe only the drop does.
pub struct Attached {
    pub output: Pin<Box<dyn AsyncRead + Send>>,
    pub errors: watch::Receiver<String>,
    pub input: Pin<Box<dyn AsyncWrite + Send>>,
}

impl Engine {
    /// What a user writes in place of `docker` to reach it.
    pub fn by_hand(&self) -> String {
        self.place.as_ref().map_or_else(|| "docker".into(), Place::docker)
    }
    /// Connects to nothing yet.
    pub fn new(reach: Reach) -> crate::model::Result<Self> {
        let docker = transport::client(&reach).map_err(|error| Failure::new("operationFailed", error))?;
        let place = match &reach {
            Reach::Place(place) => Some(place.clone()),
            #[cfg(test)]
            Reach::Tcp(_) => None,
        };
        Ok(Self {
            docker,
            reach,
            place,
            patience: PATIENCE,
            making: TaskTracker::new(),
            #[cfg(test)]
            program: Default::default(),
        })
    }
    pub fn docker(&self) -> &Docker {
        &self.docker
    }
    /// The Docker CLI, bound to this engine: that of its distribution, if it is in
    /// one. `folder` is where it works.
    pub fn cli(&self, folder: PathBuf) -> Cli {
        let endpoint = match &self.reach {
            Reach::Place(Place::Wsl { socket, .. }) => format!("unix://{socket}"),
            Reach::Place(place) => place.to_string(),
            #[cfg(test)]
            Reach::Tcp(address) => format!("tcp://{address}"),
        };
        let (program, before) = match &self.place {
            Some(Place::Wsl { distribution, .. }) => ("wsl.exe", wsl::docker(distribution, &endpoint)),
            _ => ("docker", Vec::new()),
        };
        let program = program.into();
        #[cfg(test)]
        let program = if self.program.is_empty() { program } else { self.program.clone() };
        Cli { program, before, endpoint, folder }
    }

    /// Until something listens there, for an engine whose distribution was just
    /// started: that says so before its engine does. Every other reason for no
    /// connection is final.
    pub async fn listens(&self, within: Duration) -> Answer<()> {
        const PAUSE: Duration = Duration::from_millis(500);
        let end = tokio::time::Instant::now() + within;
        loop {
            let left = end.saturating_duration_since(tokio::time::Instant::now());
            let answer = transport::raw(&self.reach, "/version");
            let answer = tokio::time::timeout(self.patience.answer.min(left), answer).await;
            match answer {
                Ok(Err(error)) => {
                    let is_early = transport::unreached(&error).is_some_and(|why| why.0.kind() == transport::NOT_ON);
                    if !is_early || tokio::time::Instant::now() + PAUSE >= end {
                        return Err(self.fault(&error, Call::Read));
                    }
                }
                // What it says is for `describe`.
                Ok(Ok(_)) => return Ok(()),
                Err(_) if tokio::time::Instant::now() >= end => {
                    return Err(Fault::Unknown(format!("{} did not answer within {} s", self.reach, within.as_secs())));
                }
                Err(_) => {}
            }
            tokio::time::sleep(PAUSE).await;
        }
    }
    /// `Refused` for an engine that cannot run services: too old, or one for
    /// other containers.
    pub async fn describe(&self) -> Answer<Described> {
        // Without a version in the path, so that an older engine says its own.
        let answer = self.ask(Call::Read, transport::raw(&self.reach, "/version")).await?;
        let version = read_version(&answer).map_err(|reason| self.unusable(reason))?;
        self.has_the_api(&answer, &version)?;
        let answer = self.ask(Call::Read, transport::raw(&self.reach, &format!("{}/info", transport::PREFIX))).await?;
        let info = read_info(&answer).map_err(|reason| self.unusable(reason))?;
        let id =
            serde_json::from_slice::<Value>(&answer).ok().and_then(|answer| Some(answer["ID"].as_str()?.to_owned()));
        let id = id.filter(|id| !id.is_empty()).ok_or_else(|| self.broken("does not say its ID"))?;
        Ok(Described { id, total_memory_bytes: info.total_memory_bytes, info, version })
    }
    fn has_the_api(&self, answer: &[u8], version: &Version) -> Answer<()> {
        let answer: Value = serde_json::from_slice(answer).unwrap_or_default();
        let number = |field: &str| {
            let (major, minor) = answer[field].as_str()?.split_once('.')?;
            Some((major.parse::<usize>().ok()?, minor.parse::<usize>().ok()?))
        };
        let wanted = (transport::API.major_version, transport::API.minor_version);
        let newest = number("ApiVersion").ok_or_else(|| self.broken("does not say the version of its API"))?;
        // It is optional in the answer.
        let oldest = number("MinAPIVersion").unwrap_or(wanted);
        let what = if newest < wanted {
            format!("has API {}.{}; a service needs {}, which came with Docker 25", newest.0, newest.1, transport::API)
        } else if oldest > wanted {
            format!("has no API before {}.{}; this Hamn uses {}", oldest.0, oldest.1, transport::API)
        } else {
            return Ok(());
        };
        let message = format!("{} is version {} and {what}", self.reach, version.version);
        Err(Fault::Refused { status: 400, message })
    }
    /// By name or ID. `Ok(None)`: none.
    pub async fn container(&self, name: &str) -> Answer<Option<Container>> {
        let found = self.docker.inspect_container(name, None::<InspectContainerOptions>);
        self.find(name, found).await?.map(|found| self.container_of(found)).transpose()
    }
    /// All with this label, those that never started too (`all=true`). One
    /// that goes meanwhile is left out.
    pub async fn containers(&self, label: &str) -> Answer<Vec<Container>> {
        let options = ListContainersOptions { all: true, filters: labelled(label), ..Default::default() };
        let mut containers = Vec::new();
        // The list has neither limits nor the end of a container.
        for listed in self.ask(Call::Read, self.docker.list_containers(Some(options))).await? {
            let id = listed.id.ok_or_else(|| self.broken("lists a container without an ID"))?;
            containers.extend(self.container(&id).await?);
        }
        Ok(containers)
    }
    /// Its ID and the engine's warnings. `Missing`: the image.
    pub async fn create(&self, name: &str, body: ContainerCreateBody) -> Answer<(String, Vec<String>)> {
        let options = CreateContainerOptions { name: Some(name.into()), ..Default::default() };
        let made = self.ask(Call::Change, self.docker.create_container(Some(options), body)).await?;
        Ok((made.id, made.warnings))
    }
    /// Returns after `101`; only then may the container be started or a byte be
    /// written. `input`: also its standard input, see `Attached`.
    pub async fn attach(&self, id: &str, input: bool) -> Answer<Attached> {
        let path = format!("{}/containers/{id}/attach?stream=1&stdin={input}&stdout=1&stderr=1", transport::PREFIX);
        let stream = self.ask(Call::Read, transport::switch(&self.reach, &path)).await?;
        let (output, writer) = tokio::io::split(stream);
        let (frames, errors) = Frames::new(output, input);
        Ok(Attached { output: Box::pin(frames), errors, input: Box::pin(writer) })
    }
    /// Success also when it runs already.
    pub async fn start(&self, id: &str) -> Answer<()> {
        self.ask(Call::Change, self.docker.start_container(id, None::<StartContainerOptions>)).await
    }
    /// SIGTERM, SIGKILL after `grace`, which counts in whole seconds. Success
    /// also when it is absent or off.
    pub async fn stop(&self, name: &str, grace: Duration) -> Answer<()> {
        let options = StopContainerOptions { t: Some(grace.as_secs() as i32), signal: None };
        let stopped = self.docker.stop_container(name, Some(options));
        absent_is_done(self.within(grace + self.patience.kill, Call::Change, stopped).await)
    }
    /// Kills and removes with its anonymous volumes. Absent is success, and so
    /// is a removal that somebody else has begun and that may still go on.
    pub async fn remove(&self, name: &str) -> Answer<()> {
        let options = RemoveContainerOptions { v: true, force: true, link: false };
        match absent_is_done(self.ask(Call::Change, self.docker.remove_container(name, Some(options))).await) {
            Err(Fault::Refused { status: 409, message }) if message.contains("already in progress") => Ok(()),
            removed => removed,
        }
    }
    /// Until it does not run (`condition=not-running`); no time limit.
    pub async fn wait(&self, id: &str) -> Answer<()> {
        let options = WaitContainerOptions { condition: "not-running".into() };
        let mut answers = pin!(self.docker.wait_container(id, Some(options)));
        match answers.next().await {
            // bollard makes an error of every exit code but 0.
            Some(Err(Error::DockerContainerWaitError { error, .. })) if error.is_empty() => Ok(()),
            Some(Ok(answer)) if answer.error.is_none() => Ok(()),
            Some(Err(error)) if !matches!(error, Error::DockerContainerWaitError { .. }) => {
                Err(self.fault(&error, Call::Read))
            }
            _ => Err(Fault::Unanswered(format!("{} stopped waiting for the container", self.reach))),
        }
    }
    /// The limits, and no restart by the engine, whatever it has now.
    pub async fn update(&self, id: &str, limits: &Limits) -> Answer<()> {
        let body = ContainerUpdateBody {
            memory: Some(limits.memory),
            memory_swap: Some(limits.memory_swap),
            nano_cpus: limits.nano_cpus,
            restart_policy: Some(RestartPolicy { name: Some(RestartPolicyNameEnum::NO), ..Default::default() }),
            ..Default::default()
        };
        self.ask(Call::Change, self.docker.update_container(id, body)).await
    }
    /// Memory in use without the page cache. `None`: it does not run, or is
    /// not there.
    pub async fn used_bytes(&self, id: &str) -> Answer<Option<u64>> {
        let mut stats = pin!(self.docker.stats(id, Some(StatsOptions { stream: false, one_shot: true })));
        let first = async { stats.next().await.transpose() };
        let memory = self.find(id, first).await?.flatten().and_then(|stats| stats.memory_stats);
        Ok(memory.and_then(|memory| {
            let details = memory.stats.unwrap_or_default();
            // The first name is that of cgroup v1.
            let pages = |v1: &str, v2: &str| details.get(v1).or(details.get(v2)).copied().unwrap_or(0);
            let (active, inactive) =
                (pages("total_active_file", "active_file"), pages("total_inactive_file", "inactive_file"));
            Some(memory.usage?.saturating_sub(active).saturating_sub(inactive))
        }))
    }
    pub async fn connect(&self, network: &str, container: &str, link_local: &[Ipv4Addr]) -> Answer<()> {
        let addresses = link_local.iter().map(Ipv4Addr::to_string).collect::<Vec<_>>();
        let ipam = EndpointIpamConfig { link_local_ips: Some(addresses), ..Default::default() };
        let body = NetworkConnectRequest {
            container: container.into(),
            endpoint_config: Some(EndpointSettings {
                ipam_config: (!link_local.is_empty()).then_some(ipam),
                ..Default::default()
            }),
        };
        self.ask(Call::Change, self.docker.connect_network(network, body)).await
    }
    pub async fn network(&self, name_or_id: &str) -> Answer<Option<Network>> {
        let found = self.docker.inspect_network(name_or_id, None::<InspectNetworkOptions>);
        let found = self.find(name_or_id, found).await?;
        found
            .map(|found| self.network_of(found.id, found.name, found.labels, found.enable_ipv6, found.ipam))
            .transpose()
    }
    pub async fn networks(&self, label: Option<&str>) -> Answer<Vec<Network>> {
        let options = ListNetworksOptions { filters: label.and_then(labelled) };
        let networks = self.ask(Call::Read, self.docker.list_networks(Some(options))).await?;
        networks
            .into_iter()
            .map(|found| self.network_of(found.id, found.name, found.labels, found.enable_ipv6, found.ipam))
            .collect()
    }
    pub async fn create_network(&self, body: NetworkCreateRequest) -> Answer<String> {
        self.ask(Call::Change, self.docker.create_network(body)).await.map(|made| made.id)
    }
    /// Absent is success.
    pub async fn remove_network(&self, id: &str) -> Answer<()> {
        absent_is_done(self.ask(Call::Change, self.docker.remove_network(id)).await)
    }
    /// The labels of the volume. `Ok(None)`: none.
    pub async fn volume(&self, name: &str) -> Answer<Option<HashMap<String, String>>> {
        Ok(self.find(name, self.docker.inspect_volume(name)).await?.map(|volume| volume.labels))
    }
    /// The labels that the volume has now: of one that was there already its
    /// own, not these.
    pub async fn create_volume(&self, name: &str, labels: HashMap<String, String>) -> Answer<HashMap<String, String>> {
        let body = VolumeCreateRequest { name: Some(name.into()), labels: Some(labels), ..Default::default() };
        self.ask(Call::Change, self.docker.create_volume(body)).await.map(|volume| volume.labels)
    }
    /// Absent is success.
    pub async fn remove_volume(&self, name: &str) -> Answer<()> {
        let options = None::<RemoveVolumeOptions>;
        absent_is_done(self.ask(Call::Change, self.docker.remove_volume(name, options)).await)
    }
    /// By name, digest or ID.
    pub async fn image(&self, name: &str) -> Answer<Option<Image>> {
        self.find(name, self.docker.inspect_image(name)).await?.map(|found| self.image_of(found)).transpose()
    }
    pub async fn tag(&self, image_id: &str, tag: &str) -> Answer<()> {
        let (repository, tag) = self.parts(tag)?;
        let options = TagImageOptions { repo: Some(repository.into()), tag: Some(tag.into()) };
        self.ask(Call::Change, self.docker.tag_image(image_id, Some(options))).await
    }
    /// The tags in `repository`, as `repository:tag`.
    pub async fn tags(&self, repository: &str) -> Answer<Vec<String>> {
        let filters = HashMap::from([("reference".to_owned(), vec![repository.to_owned()])]);
        let options = ListImagesOptions { filters: Some(filters), ..Default::default() };
        let images = self.ask(Call::Read, self.docker.list_images(Some(options))).await?;
        Ok(images.into_iter().flat_map(|image| image.repo_tags).collect())
    }
    /// Every image with the label of a build, also one without a name, with its
    /// tags.
    pub async fn labelled_images(&self) -> Answer<Vec<(String, Vec<String>)>> {
        let options =
            ListImagesOptions { all: true, filters: labelled(&format!("{LABEL}={BUILT}")), ..Default::default() };
        let images = self.ask(Call::Read, self.docker.list_images(Some(options))).await?;
        Ok(images.into_iter().map(|image| (image.id, image.repo_tags)).collect())
    }
    /// Gives `tag` to an empty image of Hamn, whose ID it returns if the engine
    /// tells it. The one that had it stays in the engine, also when this was its
    /// last name.
    pub async fn displace(&self, tag: &str) -> Answer<Option<String>> {
        let (repository, tag) = self.parts(tag)?;
        let options = CreateImageOptions {
            from_src: Some("-".into()),
            repo: Some(repository.into()),
            tag: Some(tag.into()),
            changes: vec![format!("LABEL {LABEL}={BUILT}")],
            ..Default::default()
        };
        let steps = self.docker.create_image(Some(options), Some(body_full(Default::default())), None);
        let said = steps.try_fold(None, |said, step| async { Ok(step.status.or(said)) });
        let is_id = |text: &String| text.strip_prefix("sha256:").is_some_and(|digits| digits.len() == 64);
        Ok(self.ask(Call::Change, said).await?.filter(is_id))
    }
    /// Removes a tag that Hamn gave, and the image with it only when it is `ours`,
    /// by its ID, or Hamn's empty one. This can be the last name of an image of the
    /// user (requirement 12.17): one that was registered by its ID, or whose own tag
    /// a later build took. It stays without a name then. `Some`: why the tag stays.
    /// What a kill between the two steps leaves, an empty image with the tag, goes
    /// with it at the next call. An empty image is removed by its ID, for the reason
    /// that `remove_empty` gives.
    pub async fn drop_tag(&self, tag: &str, ours: impl Fn(&str) -> bool) -> Answer<Option<String>> {
        let Some(image) = self.image(tag).await? else { return Ok(None) };
        if image.is_empty_of_hamn {
            return self.remove_by_id(&image.id).await.map(|()| None);
        }
        if ours(&image.id) {
            return self.untag(tag).await.map(|()| None);
        }
        // Not simply what has the tag now: since the import it can be another one.
        let empty = match self.displace(tag).await {
            Ok(Some(id)) => id,
            Ok(None) => match self.image(tag).await? {
                None => return Ok(None),
                Some(there) if there.is_empty_of_hamn => there.id,
                Some(_) => return Ok(Some("the engine did not give it to an empty image".into())),
            },
            Err(Fault::Refused { message, .. }) => return Ok(Some(message)),
            Err(fault) => return Err(fault),
        };
        self.remove_by_id(&empty).await.map(|()| None)
    }
    /// Removes an empty image of Hamn with its tag, by its ID: the engine can still
    /// do this after a kill, when the next command has given the tag to an image of
    /// the user. Absent is success. The engine refuses it with 409 while a container
    /// needs the image or it has another name too.
    pub async fn remove_empty(&self, image: &Image) -> Answer<()> {
        if !image.is_empty_of_hamn {
            return Err(Fault::Broken(format!("{} is not an empty image of Hamn", image.id)));
        }
        self.remove_by_id(&image.id).await
    }
    async fn remove_by_id(&self, id: &str) -> Answer<()> {
        let removed = self.docker.remove_image(id, None::<RemoveImageOptions>, None);
        absent_is_done(self.ask(Call::Change, removed).await.map(drop))
    }
    /// Removes only the tag, never an image by ID. Absent is success. The
    /// engine removes an image with its last tag, and refuses that while a
    /// container needs it.
    pub async fn untag(&self, tag: &str) -> Answer<()> {
        self.parts(tag)?;
        let removed = self.docker.remove_image(tag, None::<RemoveImageOptions>, None);
        absent_is_done(self.ask(Call::Change, removed).await.map(drop))
    }
    /// Where a symbolic link leads in the end, as an absolute path in the
    /// container; `None` when `path` is none. `Missing`: the path or the
    /// container.
    pub async fn link_target(&self, container: &str, path: &str) -> Answer<Option<String>> {
        let options = ContainerArchiveInfoOptions { path: path.into() };
        let found = self.ask(Call::Read, self.docker.get_container_archive_info(container, Some(options))).await?;
        Ok(Some(found.link_target).filter(|target| !target.is_empty()))
    }
    /// At most `cap` bytes of the tar of `path`; more is cut, not refused.
    pub async fn archive(&self, container: &str, path: &str, cap: usize) -> Answer<Vec<u8>> {
        let options = DownloadFromContainerOptions { path: path.into() };
        let pieces = self.docker.download_from_container(container, Some(options));
        let read = async {
            let (mut pieces, mut tar) = (pin!(pieces), Vec::new());
            while tar.len() < cap
                && let Some(piece) = pieces.try_next().await?
            {
                tar.extend_from_slice(&piece[..piece.len().min(cap - tar.len())]);
            }
            Ok(tar)
        };
        self.within(self.patience.archive, Call::Read, read).await
    }
    /// Unpacks into the folder `parent`. Everything in it gets the owner that
    /// the tar names, or with `to_user` the user of the container, unless that
    /// is the empty text; a user that the image does not know is `Refused`.
    /// An engine with `userns-remap` maps the numbers of a tar to those of its
    /// containers and those of a user not.
    pub async fn put_archive(&self, container: &str, parent: &str, tar: Vec<u8>, to_user: bool) -> Answer<()> {
        let copy_uidgid = to_user.then(|| "true".to_owned());
        let options = UploadToContainerOptions { path: parent.into(), copy_uidgid, ..Default::default() };
        let sent = self.docker.upload_to_container(container, Some(options), body_full(tar.into()));
        self.within(self.patience.archive, Call::Change, sent).await
    }

    async fn ask<T>(&self, call: Call, answer: impl Future<Output = Result<T, Error>>) -> Answer<T> {
        self.within(self.patience.answer, call, answer).await
    }
    async fn within<T>(
        &self,
        limit: Duration,
        call: Call,
        answer: impl Future<Output = Result<T, Error>>,
    ) -> Answer<T> {
        match tokio::time::timeout(limit, answer).await {
            Ok(answer) => answer.map_err(|error| self.fault(&error, call)),
            Err(_) => Err(call.unanswered(format!("{} did not answer within {} s", self.reach, limit.as_secs()))),
        }
    }
    /// Looks for the thing `name`; 404 is an answer.
    async fn find<T>(&self, name: &str, answer: impl Future<Output = Result<T, Error>>) -> Answer<Option<T>> {
        if name.is_empty() {
            return Ok(None);
        }
        match self.ask(Call::Read, answer).await {
            Err(Fault::Missing(_)) => Ok(None),
            answer => answer.map(Some),
        }
    }

    fn fault(&self, error: &Error, call: Call) -> Fault {
        let engine = &self.reach;
        if let Some(cause) = transport::unreached(error) {
            return Fault::Unreached(format!("cannot reach {engine}: {cause}"));
        }
        if let Some(said) = transport::said(error) {
            return Fault::Unknown(format!("the connection to {engine} broke: {said}"));
        }
        let unreadable = match error {
            // It comes after the head, which has said 200.
            Error::DockerStreamError { error } => {
                return Fault::Refused { status: 500, message: format!("{engine} answers: {}", shown(error)) };
            }
            Error::DockerResponseServerError { status_code: 404, message } => {
                return Fault::Missing(format!("{engine} answers: {}", shown(message)));
            }
            Error::DockerResponseServerError { status_code, message } => {
                let message = format!("{engine} answers {status_code}: {}", shown(message));
                return Fault::Refused { status: *status_code, message };
            }
            Error::RequestTimeoutError => return call.unanswered(format!("{engine} did not answer in time")),
            _ if transport::too_large(error) => {
                format!("{engine} answers with more than {} bytes", transport::ANSWER_MAX)
            }
            Error::HyperResponseError { err } if err.is_parse() => format!("{engine} does not answer in HTTP"),
            // The parser quotes the answer, and that of a container has the
            // secrets of its environment.
            Error::JsonDataError { .. }
            | Error::JsonSerdeError { .. }
            | Error::StrParseError { .. }
            | Error::Base64DecodeError { .. }
            | Error::HttpHeaderNotFoundError(_)
            | Error::HttpHeaderToStrError { .. } => format!("{engine} gives an answer that Hamn cannot read"),
            _ => return call.unanswered(format!("the connection to {engine} broke: {}", shown(&error.to_string()))),
        };
        match call {
            Call::Read => Fault::Broken(unreadable),
            Call::Change => Fault::Unknown(unreadable),
        }
    }
    fn unusable(&self, reason: Unusable) -> Fault {
        let message = format!("{}: {reason}", self.reach);
        match reason {
            Unusable::Answer(_) | Unusable::Field(..) => Fault::Broken(message),
            Unusable::System(_) | Unusable::Architecture(_) => Fault::Refused { status: 400, message },
        }
    }
    fn broken(&self, what: &str) -> Fault {
        Fault::Broken(format!("{} {what}", self.reach))
    }

    /// Repository and tag. An ID or a digest is no tag, though Docker takes
    /// each of them for an image.
    fn parts<'a>(&self, name: &'a str) -> Answer<(&'a str, &'a str)> {
        name.rsplit_once(':')
            .filter(|(repository, tag)| {
                !repository.is_empty() && *repository != "sha256" && !repository.contains('@') && !tag.contains('/')
            })
            .filter(|(_, tag)| !tag.is_empty())
            .ok_or_else(|| Fault::Broken(format!("{} is not the tag of an image", shown(name))))
    }

    fn container_of(&self, found: ContainerInspectResponse) -> Answer<Container> {
        let read = || {
            let (state, host, config) = (found.state?, found.host_config?, found.config?);
            let restarts = host.restart_policy.and_then(|policy| policy.name);
            let networks = found.network_settings.and_then(|settings| settings.networks).unwrap_or_default();
            Some(Container {
                id: found.id?,
                name: found.name?.trim_start_matches('/').to_owned(),
                labels: config.labels.unwrap_or_default().into_iter().collect(),
                running: state.running? || state.paused == Some(true) || state.restarting == Some(true),
                was_started: state.status != Some(ContainerStateStatusEnum::CREATED),
                exit_code: state.exit_code?,
                out_of_memory: state.oom_killed == Some(true),
                error: state.error.unwrap_or_default(),
                limits: Reported {
                    memory: host.memory.unwrap_or(0),
                    memory_swap: host.memory_swap.unwrap_or(0),
                    nano_cpus: host.nano_cpus.unwrap_or(0),
                },
                restarts: !matches!(restarts, None | Some(RestartPolicyNameEnum::EMPTY | RestartPolicyNameEnum::NO)),
                image_id: found.image?,
                user: config.user.unwrap_or_default(),
                network_mode: host.network_mode.unwrap_or_default(),
                networks: networks.into_iter().map(|(name, endpoint)| (name, endpoint_of(endpoint))).collect(),
                extra_hosts: host.extra_hosts.unwrap_or_default(),
                volumes: found
                    .mounts
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|mount| mount.typ.as_deref() == Some("volume"))
                    .filter_map(|mount| Some((mount.name?, mount.destination?)))
                    .collect(),
            })
        };
        read().ok_or_else(|| self.broken("leaves out what every container has"))
    }
    fn network_of(
        &self,
        id: Option<String>,
        name: Option<String>,
        labels: Option<HashMap<String, String>>,
        ipv6: Option<bool>,
        ipam: Option<Ipam>,
    ) -> Answer<Network> {
        let (id, name) = id.zip(name).ok_or_else(|| self.broken("leaves out what every network has"))?;
        let ranges = ipam.and_then(|ipam| ipam.config).unwrap_or_default();
        Ok(Network {
            id,
            name,
            labels: labels.unwrap_or_default().into_iter().collect(),
            ipv6: ipv6 == Some(true),
            subnets: ranges.into_iter().filter_map(|range| range.subnet).collect(),
        })
    }
    fn image_of(&self, found: ImageInspect) -> Answer<Image> {
        let is_empty_of_hamn = is_empty_of_hamn(&found);
        let (id, architecture) =
            found.id.zip(found.architecture).ok_or_else(|| self.broken("leaves out what every image has"))?;
        let config = found.config.unwrap_or_default();
        let has_command = [config.entrypoint, config.cmd].into_iter().flatten().any(|words| !words.is_empty());
        let (volumes, user) = (config.volumes.unwrap_or_default(), config.user.unwrap_or_default());
        Ok(Image { id, architecture, volumes, user, has_command, is_empty_of_hamn })
    }
}

#[derive(Clone, Debug)]
pub struct Image {
    pub id: String,
    pub architecture: String,
    pub volumes: Vec<String>,
    pub user: String,
    /// Its own `ENTRYPOINT` or `CMD`.
    pub has_command: bool,
    /// What `displace` makes, and nothing that an image of the user can be.
    pub is_empty_of_hamn: bool,
}
/// By what is in it, since nothing records its ID and each has another one. Engines
/// with either image store show it the same. Its only layer is the SHA-256 of no
/// bytes: a tar, even one without files, is longer, and so is a layer of a build.
/// What somebody builds or commits from it has that layer too, but not the comment
/// of an import.
fn is_empty_of_hamn(image: &ImageInspect) -> bool {
    const OF_NOTHING: &str = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    let layers = image.root_fs.as_ref().and_then(|root| root.layers.as_deref()).unwrap_or_default();
    let mut config = image.config.clone().unwrap_or_default();
    let labels = config.labels.take().unwrap_or_default();
    // The engine writes these as empty, or bollard makes that of its `null`.
    for text in [&mut config.user, &mut config.working_dir] {
        text.take_if(|text| text.is_empty());
    }
    for list in [&mut config.volumes, &mut config.exposed_ports] {
        list.take_if(|list| list.is_empty());
    }
    layers == [OF_NOTHING]
        && image.comment.as_deref() == Some("Imported from -")
        && labels == HashMap::from([(LABEL.to_owned(), BUILT.to_owned())])
        && config == ImageConfig::default()
}

fn labelled(label: &str) -> Option<HashMap<String, Vec<String>>> {
    Some(HashMap::from([("label".into(), vec![label.into()])]))
}
/// The ID of the network, and the link-local addresses that were asked for.
fn endpoint_of(endpoint: EndpointSettings) -> (String, Vec<Ipv4Addr>) {
    let addresses = endpoint.ipam_config.and_then(|config| config.link_local_ips).unwrap_or_default();
    (endpoint.network_id.unwrap_or_default(), addresses.iter().filter_map(|address| address.parse().ok()).collect())
}
fn absent_is_done(answer: Answer<()>) -> Answer<()> {
    match answer {
        Err(Fault::Missing(_)) => Ok(()),
        answer => answer,
    }
}
/// Words of the engine for a message: short, and nothing that a terminal would
/// act on. `switch::hidden_in` finds a secret in them all the same.
fn shown(text: &str) -> String {
    match text.char_indices().nth(1000) {
        Some((end, _)) => printable(&text[..end]) + CUT,
        None => printable(text),
    }
}
/// Where `shown` has left out the rest.
pub const CUT: &str = "…";
/// `text` as `shown` has it.
pub fn printable(text: &str) -> String {
    text.chars().map(|character| if character.is_control() { ' ' } else { character }).collect()
}

/// What a container prints, out of the frames in which Docker sends it: one
/// byte that names the stream, three of nothing, the length, the bytes.
/// Not bollard's reader: that takes a stream that breaks off after the head of
/// a frame for one that has ended.
struct Frames<R> {
    stream: R,
    head: [u8; 8],
    /// Bytes of the head that are there; 0 between two frames.
    read: usize,
    /// Bytes of the frame that are still to come.
    left: usize,
    /// Where standard error goes when it does not belong to the output.
    errors: Option<watch::Sender<String>>,
}
const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const ERRORS_MAX: usize = 4096;

impl<R> Frames<R> {
    fn new(stream: R, apart: bool) -> (Self, watch::Receiver<String>) {
        let (sender, errors) = watch::channel(String::new());
        (Self { stream, head: [0; 8], read: 0, left: 0, errors: apart.then_some(sender) }, errors)
    }
}
impl<R: AsyncRead + Unpin> AsyncRead for Frames<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = &mut *self;
        // No bytes would mean the end, so a frame that has none for the caller
        // is passed over.
        while buffer.remaining() > 0 {
            if this.left == 0 {
                let mut head = ReadBuf::new(&mut this.head[this.read..]);
                ready!(Pin::new(&mut this.stream).poll_read(context, &mut head))?;
                match head.filled().len() {
                    0 if this.read == 0 => return Poll::Ready(Ok(())),
                    0 => return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into())),
                    count => this.read += count,
                }
                if this.read == this.head.len() {
                    let [STDOUT | STDERR, 0, 0, 0, length @ ..] = this.head else {
                        return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, "no frame of Docker")));
                    };
                    this.read = 0;
                    this.left = u32::from_be_bytes(length) as usize;
                }
                continue;
            }
            let apart = this.errors.as_ref().filter(|_| this.head[0] == STDERR);
            let mut aside = [0; 512];
            let room = if apart.is_some() { this.left.min(aside.len()) } else { this.left.min(buffer.remaining()) };
            let mut piece =
                ReadBuf::new(if apart.is_some() { &mut aside[..room] } else { buffer.initialize_unfilled_to(room) });
            ready!(Pin::new(&mut this.stream).poll_read(context, &mut piece))?;
            let count = piece.filled().len();
            if count == 0 {
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            this.left -= count;
            let Some(errors) = apart else {
                buffer.advance(count);
                return Poll::Ready(Ok(()));
            };
            errors.send_modify(|text| {
                let rest = ERRORS_MAX.saturating_sub(text.len());
                let more = String::from_utf8_lossy(&aside[..count.min(rest)]);
                text.extend(more.chars().filter(|character| *character == '\n' || !character.is_control()));
            });
        }
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
#[path = "engine_live.rs"]
mod live;
#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
