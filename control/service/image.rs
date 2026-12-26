//! The image of a definition: found or built. Knows no service, no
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
/// What is left of these 5 s for the temporary tag, whatever the engine does.
const FORGET: Duration = Duration::from_millis(900);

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
/// macOS. `reference`: one that the engine has.
/// Every failure has the details of stage `build`, with at most 50 lines and 16
/// KiB of output and no secret in them. Cancel ends the child and its group
/// within 5 s. `events`: progress; without them it goes to standard error.
/// `recorded`: what is known to be Hamn's of what this engine may have. `secrets`:
/// values of the service that this environment need not have; a file of the build
/// can hold one of them too.
pub async fn choose(
    engine: &Engine,
    source: &Source,
    recorded: &[Ours],
    secrets: &[Vec<u8>],
    cancel: &CancellationToken,
    events: Option<&Events>,
) -> Result<Chosen> {
    let mut hidden = source.build.as_ref().map(|build| values(&build.hidden)).unwrap_or_default();
    hidden.extend_from_slice(secrets);
    let mut log = Log { shown: Some((events.is_none(), events.cloned())), ..Log::new(patterns(hidden)) };
    let chosen = match (&source.build, &source.reference) {
        (Some(build), _) => built(engine, build, recorded, cancel, &mut log).await,
        (None, Some(reference)) => {
            found(engine, reference).await.map(|image| Chosen { image, is_ours: false, temporary: None })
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
/// For --dry-run: what `choose` would find, without a build.
pub async fn look(engine: &Engine, source: &Source) -> Result<Option<Image>> {
    match &source.reference {
        Some(reference) => engine.image(reference).await.map_err(|fault| fault.failure("find the image")),
        None => Ok(None),
    }
}
/// For --dry-run: what Docker's own check says of the build, in the members of
/// macOS; also why it could not be made. Within `time`. `secrets` as for `choose`.
pub async fn check(
    engine: &Engine,
    build: &Build,
    secrets: &[Vec<u8>],
    time: Duration,
    cancel: &CancellationToken,
) -> Value {
    // Docker puts the value of an argument into what it says of a line.
    let args = build.args.iter().map(|(_, value)| value.clone().into_bytes());
    let hidden = values(&build.hidden).into_iter().chain(args).chain(secrets.iter().cloned());
    let mut log = Log::new(patterns(hidden.collect()));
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

async fn found(engine: &Engine, reference: &str) -> Result<Image> {
    let image = engine.image(reference).await.map_err(|fault| fault.failure("find the image"))?;
    image.ok_or_else(|| absent(reference))
}
/// Hamn downloads nothing itself (requirement 13.2).
pub fn absent(reference: &str) -> Failure {
    let mut message = format!("the Docker Engine has no image {reference}");
    // An ID names none in a registry.
    if !reference.starts_with("sha256:") {
        message += &format!("; to get it: docker pull {reference}");
    }
    Failure::new("notFound", message)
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
    let temporary = docker_build::temporary_tag(wake::random()?);
    // What a build that was killed in `forget` left. The same step of another one
    // that goes on has nothing to do then.
    let repository = temporary.trim_end_matches(|letter| letter != ':');
    for (id, _) in there.iter().filter(|(_, tags)| tags.iter().any(|tag| tag.starts_with(repository))) {
        if let Ok(Some(empty)) = engine.image(id).await && empty.is_empty_of_hamn {
            let _ = engine.remove_empty(&empty).await;
        }
    }
    let theirs: Vec<_> = there.into_iter().filter(|(id, tags)| !is_recorded(id, tags)).map(|(id, _)| id).collect();
    let is_ours = |id: &str| !theirs.iter().any(|theirs| theirs == id);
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
            let late = async {
                cancel.cancelled().await;
                tokio::time::sleep(FORGET).await;
            };
            let left = tokio::select! {
                left = forget(engine, &temporary, is_ours) => left,
                () = late => Some(format!("the temporary tag {temporary} may stay in the Docker Engine, which did not answer in time")),
            };
            if let Some(left) = left {
                log.show(&switch::hidden_in(&left, &log.secrets)).await;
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
