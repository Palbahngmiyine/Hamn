//! The image of a definition: found, pulled or built. Knows no service, no
//! container and no lock. Used by apply only, which judges whether the image can
//! run and gives it the tag that keeps it.
use super::{
    engine::{Engine, Image},
    spec::{Build, Source},
    switch, wake,
};
use crate::{
    build_text::{Limit, Log, patterns},
    docker_build,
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
    /// Nobody but Hamn made it: it was built, and was not there before.
    pub is_ours: bool,
    /// The name that the build gave it: for `forget`, once the image has the tag of
    /// the service or nobody wants it.
    pub temporary: Option<String>,
}
/// An image that Hamn built for a service, and the tag that keeps it.
pub struct Ours {
    pub id: String,
    pub tag: String,
}
/// `build`: `docker buildx build` as a child in its own group, with the texts of
/// macOS. `reference`: the engine's, pulled when absent.
/// Every failure has the details of stage `build`, with at most 50 lines and 16
/// KiB of output and no secret in them. Cancel ends the child and its group
/// within 5 s. `events`: progress; without them it goes to standard error.
/// `recorded`: what is known to be Hamn's of what this engine may have.
pub async fn choose(
    engine: &Engine,
    source: &Source,
    recorded: &[Ours],
    cancel: &CancellationToken,
    events: Option<&Events>,
) -> Result<Chosen> {
    let hidden = source.build.as_ref().map(|build| values(&build.hidden)).unwrap_or_default();
    let mut log = Log { shown: Some((events.is_none(), events.cloned())), ..Log::new(patterns(hidden)) };
    let chosen = match (&source.build, &source.reference) {
        (Some(build), _) => built(engine, build, recorded, cancel, &mut log).await,
        (None, Some(reference)) => {
            let image = found(engine, reference, cancel, &log).await;
            image.map(|image| Chosen { image, is_ours: false, temporary: None })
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
pub async fn check(engine: &Engine, build: &Build, time: Duration, cancel: &CancellationToken) -> Value {
    // Docker puts the value of an argument into what it says of a line.
    let args = build.args.iter().map(|(_, value)| value.clone().into_bytes());
    let mut log = Log::new(patterns(values(&build.hidden).into_iter().chain(args).collect()));
    let time = time.saturating_sub(CHECK_GRACE);
    let limit = Limit { cancel, end: Instant::now() + time, seconds: time.as_secs(), grace: CHECK_GRACE };
    match prepared(engine, build, &limit, &mut log).await {
        Ok((command, _folder)) => command.check(&limit, &mut log).await,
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
    build: &Build,
    recorded: &[Ours],
    cancel: &CancellationToken,
    log: &mut Log,
) -> Result<Chosen> {
    let limit =
        Limit { cancel, end: Instant::now() + Duration::from_secs(24 * 3600), seconds: 24 * 3600, grace: GRACE };
    let (command, _folder) = prepared(engine, build, &limit, log).await?;
    // A build can come to an image that the user has, see `docker_build::LABEL`.
    let there = engine.labelled_images().await.map_err(|fault| fault.failure("look for images of earlier builds"))?;
    let is_recorded = |id: &str, tags: &[String]| recorded.iter().any(|ours| ours.id == id && tags.contains(&ours.tag));
    let theirs: Vec<_> = there.into_iter().filter(|(id, tags)| !is_recorded(id, tags)).map(|(id, _)| id).collect();
    let is_ours = |id: &str| !theirs.iter().any(|theirs| theirs == id);
    let temporary = docker_build::temporary_tag(wake::random()?);
    log.show("Building the image").await;
    let made = async {
        command.run(&temporary, &limit, log).await?;
        let image = engine.image(&temporary).await.map_err(|fault| fault.failure("find the image that was built"))?;
        image.ok_or_else(|| Failure::new("operationFailed", "the Docker Engine does not know the image that it built"))
    }
    .await;
    match made {
        Ok(image) => Ok(Chosen { is_ours: is_ours(&image.id), image, temporary: Some(temporary) }),
        Err(failure) => {
            // Also after a cancel: the build may have come to its tag.
            if let Some(left) = forget(engine, &temporary, is_ours).await {
                log.show(&left).await;
            }
            Err(failure)
        }
    }
}
/// Removes the temporary tag, and the image if it is `ours`, by its ID, and has no
/// other. A sentence when the tag stays.
pub async fn forget(engine: &Engine, temporary: &str, ours: impl Fn(&str) -> bool) -> Option<String> {
    let left = engine.drop_tag(temporary, ours).await;
    let why = left.unwrap_or_else(|fault| Some(fault.failure("remove it").message))?;
    Some(format!("the temporary tag {temporary} stays in the Docker Engine: {why}"))
}
/// The command, and the empty folder that it works in.
async fn prepared(
    engine: &Engine,
    build: &Build,
    limit: &Limit<'_>,
    log: &mut Log,
) -> Result<(docker_build::Build, Folder)> {
    let secrets = docker_build::secrets(build.secrets.iter().map(String::as_str))?;
    let path = |path: &std::path::Path| {
        let text = path.to_str().ok_or_else(|| Failure::new("invalidRequest", "a path of image.build is no UTF-8"))?;
        Ok(text.to_owned())
    };
    let folder = Folder::new().map_err(|error| Failure::new("operationFailed", format!("no folder to build in: {error}")))?;
    let command = docker_build::Build {
        cli: engine.cli(folder.0.clone())?,
        platform: None,
        context: path(&build.context)?,
        dockerfile: path(&build.dockerfile)?,
        args: build.args.clone(),
        secrets,
    };
    command.cli.has_buildx(log, limit).await?;
    Ok((command, folder))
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
