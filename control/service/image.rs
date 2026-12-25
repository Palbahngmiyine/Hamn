//! The image of a definition: found, pulled or built. Knows no service, no
//! container and no lock. Used by apply only, which judges whether the image can
//! run and gives it the tag that keeps it.
use super::{
    engine::{Engine, Image},
    spec::{Build, Source},
    store::Place,
    switch, wake,
    wsl::{self, Windows},
};
use crate::{
    build_text::{Limit, Log, patterns},
    docker_build::{self, Secret},
    model::{Failure, Result},
    stream::Events,
};
use serde_json::{Value, json};
use std::{collections::VecDeque, io, path::PathBuf, time::Duration};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// A build that is told to end has this long; then it is killed. A cancel is
/// over in 5 s.
const GRACE: Duration = Duration::from_secs(4);
/// The same for Docker's check of a dry run, which changes nothing.
const CHECK_GRACE: Duration = Duration::from_secs(1);

pub struct Chosen {
    pub image: Image,
    /// The only name of an image that was built, which goes with it: for `forget`,
    /// once the image has the tag of the service or nobody wants it.
    pub temporary: Option<String>,
}
/// `build`: `docker buildx build` as a child in its own group, with the texts of
/// macOS. `reference`: the engine's, pulled when absent.
/// Every failure has the details of stage `build`, with at most 50 lines and 16
/// KiB of output and no secret in them. Cancel ends the child and its group
/// within 5 s. `events`: progress; without them it goes to standard error.
pub async fn choose(
    engine: &Engine,
    windows: &Windows,
    source: &Source,
    cancel: &CancellationToken,
    events: Option<&Events>,
) -> Result<Chosen> {
    let hidden = source.build.as_ref().map(|build| values(&build.hidden)).unwrap_or_default();
    let mut log = Log { shown: Some((events.is_none(), events.cloned())), ..Log::new(patterns(hidden)) };
    let chosen = match (&source.build, &source.reference) {
        (Some(build), _) => built(engine, windows, build, cancel, &mut log).await,
        (None, Some(reference)) => {
            found(engine, reference, cancel, &log).await.map(|image| Chosen { image, temporary: None })
        }
        (None, None) => Err(Failure::new("configurationInvalid", "the definition has no image")),
    };
    chosen.map_err(|failure| failed(failure, &log.tail))
}
fn failed(failure: Failure, output: &VecDeque<String>) -> Failure {
    let mut details = switch::details("build");
    details["output"] = json!(output);
    Failure { details: Some(details), ..failure }
}
/// For --dry-run: what `choose` would find, without a build or a pull.
pub async fn look(engine: &Engine, source: &Source) -> Result<Option<Image>> {
    match &source.reference {
        Some(reference) => engine.image(reference).await.map_err(|fault| fault.failure("find the image")),
        None => Ok(None),
    }
}
/// For --dry-run: what Docker's own check says of the build, in the members of
/// macOS; also why it could not be made. Within `time`.
pub async fn check(
    engine: &Engine,
    windows: &Windows,
    build: &Build,
    time: Duration,
    cancel: &CancellationToken,
) -> Value {
    // Docker puts the value of an argument into what it says of a line.
    let args = build.args.iter().map(|(_, value)| value.clone().into_bytes());
    let mut log = Log::new(patterns(values(&build.hidden).into_iter().chain(args).collect()));
    let time = time.saturating_sub(CHECK_GRACE);
    let limit = Limit { cancel, end: Instant::now() + time, seconds: time.as_secs(), grace: CHECK_GRACE };
    match prepared(engine, windows, build, false, &limit, &mut log).await {
        Ok((command, _folders)) => command.check(&limit, &mut log).await,
        Err(failure) => limit.not_checked(failure),
    }
}
/// Of those that this environment has.
fn values(names: &[String]) -> Vec<Vec<u8>> {
    let values = names.iter().filter_map(std::env::var_os);
    values.map(|value| value.into_encoded_bytes()).collect()
}

async fn found(engine: &Engine, reference: &str, cancel: &CancellationToken, log: &Log) -> Result<Image> {
    let image = async || engine.image(reference).await.map_err(|fault| fault.failure("find the image"));
    if let Some(image) = image().await? {
        return Ok(image);
    }
    let missing = |why: String| Failure::new("notFound", format!("the Docker Engine has no image {reference}{why}"));
    if reference.starts_with("sha256:") {
        return Err(missing(", and an ID names none in a registry".into()));
    }
    log.show(&format!("Pulling {reference}")).await;
    let (steps, mut told) = tokio::sync::mpsc::unbounded_channel();
    let pull = async {
        let pulled = engine.pull(reference, |step| drop(steps.send(step.to_owned()))).await;
        drop(steps);
        pulled
    };
    let show = async {
        while let Some(step) = told.recv().await {
            log.show(&step).await;
        }
    };
    tokio::select! {
        (pulled, ()) = async { tokio::join!(pull, show) } => pulled.map_err(|fault| {
            let failure = fault.failure(&format!("pull {reference}"));
            let hint = "; an image that needs a login has to be there before: docker pull";
            Failure { message: format!("{}{hint}", failure.message), ..failure }
        })?,
        () = cancel.cancelled() => return Err(Failure::new("cancelled", "cancelled before anything was changed")),
    }
    image().await?.ok_or_else(|| missing(" after it was pulled".into()))
}

async fn built(
    engine: &Engine,
    windows: &Windows,
    build: &Build,
    cancel: &CancellationToken,
    log: &mut Log,
) -> Result<Chosen> {
    let limit =
        Limit { cancel, end: Instant::now() + Duration::from_secs(24 * 3600), seconds: 24 * 3600, grace: GRACE };
    let (command, _folders) = prepared(engine, windows, build, true, &limit, log).await?;
    let temporary = docker_build::temporary_tag(wake::random()?);
    log.show("Building the image").await;
    let made = async {
        command.run(&temporary, &limit, log).await?;
        let image = engine.image(&temporary).await.map_err(|fault| fault.failure("find the image that was built"))?;
        image.ok_or_else(|| Failure::new("operationFailed", "the Docker Engine does not know the image that it built"))
    }
    .await;
    match made {
        Ok(image) => Ok(Chosen { image, temporary: Some(temporary) }),
        Err(failure) => {
            // Also after a cancel: the build may have come to its tag.
            if let Some(left) = forget(engine, &temporary).await {
                log.show(&left).await;
            }
            Err(failure)
        }
    }
}
/// Removes the temporary tag, and the image if it has no other. A sentence when
/// it stays.
pub async fn forget(engine: &Engine, temporary: &str) -> Option<String> {
    engine.untag(temporary).await.err().map(|fault| {
        let why = fault.failure("remove it").message;
        format!("the temporary tag {temporary} stays in the Docker Engine: {why}")
    })
}
/// The command, and the folders that go with it: the empty one that it works in,
/// and one with the secrets of a build in a distribution. `builds`: for a build,
/// since a check needs no value of a secret.
async fn prepared(
    engine: &Engine,
    windows: &Windows,
    build: &Build,
    builds: bool,
    limit: &Limit<'_>,
    log: &mut Log,
) -> Result<(docker_build::Build, (Folder, Option<Private>))> {
    let secrets = docker_build::secrets(build.secrets.iter().map(String::as_str))?;
    let no_folder = |error| Failure::new("operationFailed", format!("no folder to build in: {error}"));
    let folder = Folder::new().map_err(no_folder)?;
    let cli = engine.cli(folder.0.clone());
    let mut private = None;
    let found = async {
        let Some(Place::Wsl { distribution, .. }) = &engine.place else {
            let path = |path: &std::path::Path| {
                wsl::plain(path).ok_or_else(|| Failure::new("invalidRequest", "a path of image.build is no UTF-8"))
            };
            let secrets = secrets.into_iter().map(|(name, value)| (name, Secret::Value(value))).collect();
            return Ok((path(&build.context)?, path(&build.dockerfile)?, secrets));
        };
        let context = windows.path(distribution, &build.context).await?;
        let dockerfile = windows.path(distribution, &build.dockerfile).await?;
        if !builds || secrets.is_empty() {
            return Ok((context, dockerfile, Vec::new()));
        }
        let folder = &private.insert(Private(Folder::new().map_err(no_folder)?)).0.0;
        Ok((context, dockerfile, wsl::secrets(windows, distribution, folder, &secrets).await?))
    };
    let (context, dockerfile, secrets) = tokio::select! {
        found = found => found?,
        failure = limit.over() => return Err(failure),
    };
    let command = docker_build::Build { cli, platform: None, context, dockerfile, args: build.args.clone(), secrets };
    command.cli.has_buildx(log, limit).await?;
    Ok((command, (folder, private)))
}
/// A folder whose files hold secrets, and go with it, also after a cancel and when
/// not all of them were written.
struct Private(Folder);
impl Drop for Private {
    fn drop(&mut self) {
        for file in std::fs::read_dir(&self.0.0).into_iter().flatten().flatten() {
            let _ = std::fs::remove_file(file.path());
        }
    }
}
/// New, empty, private to this user, and gone with this value.
struct Folder(PathBuf);
impl Folder {
    fn new() -> io::Result<Self> {
        let random = wake::random::<16>().map_err(|failure| io::Error::other(failure.message))?;
        let name: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let path = std::env::temp_dir().join(format!("hamn-build-{name}"));
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut std::fs::DirBuilder::new(), 0o700).create(&path)?;
        #[cfg(windows)]
        std::fs::create_dir(&path)?;
        Ok(Self(path))
    }
}
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

#[cfg(all(test, unix))]
#[path = "image_tests.rs"]
mod tests;
#[cfg(all(test, unix))]
#[path = "image_live.rs"]
mod live;
