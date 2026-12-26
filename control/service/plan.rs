//! The answer of `vm apply --dry-run`: what the change would do, in the members
//! of macOS, and what it would lose, interrupt or be refused for. Writes and
//! makes nothing, on this computer or in the engine, so that what only a helper
//! container can tell is said to be not checked.
use super::{
    address::Openers,
    admission,
    apply::{self, LOST, Present, field},
    engine::{Described, Engine},
    image,
    policy::{Definition, change::Change, identity::Object},
    replace::{self, AWAY_SECONDS, Before},
    spec::{self, Source},
    store::Place,
    view, wake,
    wake::Context,
};
use crate::model::Result;
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// For Docker's check of a build.
const CHECK: Duration = Duration::from_secs(60);

pub struct About<'a> {
    pub place: &'a Place,
    pub engine: &'a Engine,
    pub described: &'a Described,
    /// SHA-256 of the definition file as it is.
    pub file_version: String,
    /// To another engine than the recorded one.
    pub moves: bool,
    pub until: Instant,
}
/// `next` has passed the checks of `apply`, and has no image yet.
pub async fn plan(
    context: &Context,
    openers: &Openers,
    about: About<'_>,
    present: Present,
    mut next: Definition,
    source: &Source,
    cancel: &CancellationToken,
) -> Result<Value> {
    let service = context.service();
    let (mut warnings, mut volumes) = (Vec::new(), Vec::new());
    // `checked`: the engine was asked and has it, so that no ID is a refusal.
    let (checked, unknown) = match (&source.reference, image::look(about.engine, source).await?) {
        (Some(_), Some(image)) => match apply::usable(&image, about.described, &next) {
            Ok(()) => {
                next.set(field("stored.imageId"), &image.id).map_err(wake::not_valid)?;
                volumes = image.volumes;
                (true, None)
            }
            Err(refused) => {
                warnings.push(format!("vm apply would be refused: {}", refused.message));
                (true, Some(refused.message))
            }
        },
        (Some(named), None) => {
            let refused = image::absent(about.engine, named).message;
            warnings.push(format!("vm apply would be refused: {refused}"));
            (true, Some(refused))
        }
        (None, _) => (false, Some("the image would have to be built first".into())),
    };
    let shown = view::shown(&next)?;
    let mount = next.string(field("data.mountPoint")).map(str::to_owned);
    let is_new = present.definition.is_none();
    let (mut action, changes, change, keys) = match &present.definition {
        None => ("create", json!([]), Change::NewContainer, Vec::new()),
        Some(present) => {
            let (change, keys) = apply::compare(present, &next)?;
            let action = if change == Change::Same && !about.moves { "none" } else { "configure" };
            (action, apply::changes(present, &next)?, change, keys)
        }
    };
    let change = match change {
        Change::NewContainer if !is_new && !about.moves && replace::would_take_the_number(service, &next)? => {
            Change::Resources
        }
        change => change,
    };
    let spec = spec::spec(&next)?;
    let secrets = spec::secrets(&next);
    drop(next);
    let version = present.version;

    let is_replaced = about.moves || change == Change::NewContainer;
    let container = if is_new {
        "created"
    } else if is_replaced {
        "replaced"
    } else if unknown.is_some() {
        "unknown"
    } else {
        "kept"
    };
    if action == "none" && unknown.is_some() {
        action = "unknown";
        let when = if source.build.is_some() { "after the build" } else { "when the image is there" };
        warnings.push(format!("the definition is unchanged; whether the service is replaced is known only {when}"));
    }
    let mut check = Value::Null;
    if let Some(build) = &source.build {
        let time = CHECK.min(about.until.saturating_duration_since(Instant::now()));
        check = image::check(about.engine, &context.engines.windows, build, &secrets, time, cancel).await;
        if let Some(error) = check["error"]["message"].as_str() {
            warnings.push(format!("the build would fail: {error}"));
        }
    }
    match container {
        "replaced" if about.moves => {
            warnings.push(format!("the service moves to another Docker Engine, where its container is a new one: {LOST}"));
        }
        "replaced" => warnings.push(format!("the container is replaced, since {} changes: {LOST}", keys.join(", "))),
        "unknown" => warnings.push(format!("the container is replaced if this is another image than the present one: {LOST} then")),
        _ => {}
    }

    if !is_new && action != "none" {
        let state = replace::state(context, openers).await;
        let is = match &state {
            Ok(Before::Stopped) => None,
            Ok(Before::Asleep) => Some("open and would wake for a connection"),
            Ok(Before::Awake) => Some("running"),
            Err(_) => Some("in an unknown state"),
        };
        if let Some(is) = is {
            let more = if !spec.connects.is_empty() {
                ", and longer when a service of connects has to start first"
            } else {
                ""
            };
            warnings.push(format!(
                "the service is {is}: vm apply --start stops the present version once the new one can be started, and open connections end. \
                 If the new version does not answer, it can take up to {AWAY_SECONDS} s until the previous one answers again{more}. Without --start vm apply is refused until vm stop"
            ));
        }
    }
    let holdings = service.holdings()?;
    let volume = service.names().name(&Object::Volume);
    let recorded = holdings.as_ref().filter(|_| !about.moves).and_then(|holdings| holdings.volume.as_ref());
    if let Some(mount) = &mount {
        if !is_new {
            warnings.push(format!(
                "the data volume is not rolled back: what a new version writes in {mount} stays, also when vm apply --start goes back to the previous version"
            ));
        }
        match recorded {
            Some(_) if is_new => {
                warnings.push(format!("the data volume {volume} of before would be used again, with its contents, if it is still there"));
            }
            Some(_) => {}
            None => warnings.push(format!("a volume {volume} would be made, or the one of this service that is there be used")),
        }
    } else if recorded.is_some() {
        warnings.push(format!("the data volume {volume} stays and is not used: the definition has no data"));
    }
    if container == "created" || container == "replaced" {
        warnings.extend(apply::unkept(&volumes, &spec));
    }
    warnings.extend(apply::shown_by_inspect(&spec));
    let refused = |why: String| Some(format!("vm apply --start would be refused now: {why}"));
    let not_checked = |why: &str| Some(format!("whether there is memory for the service was not checked: {why}"));
    let foretold = match admission::settings() {
        Err(wrong) => refused(wrong.message),
        Ok(_) if about.moves => not_checked("the service would be in another Docker Engine than before"),
        Ok(settings) => match admission::foretell(&context.engines, service, &spec, &settings.limits).await {
            Ok(Ok(_)) => None,
            Ok(Err(refusal)) => refused(admission::sentence(&refusal)),
            Err(why) => not_checked(&why),
        },
    };
    warnings.extend(foretold);

    let mut answer = json!({
        "profile": context.name,
        "kind": "Service",
        "action": action,
        "changes": changes,
        "dryRun": true,
        "version": version,
        "definitionVersion": about.file_version,
        "definition": shown,
        "image": {
            "id": unknown.is_none().then_some(spec.image_id),
            "checked": checked,
            "reason": unknown,
        },
        "rootDisk": container,
        "engine": holdings.as_ref().filter(|_| !about.moves).map_or_else(
            || json!({"place": about.place.to_string(), "sameKernel": null}),
            view::engine,
        ),
    });
    if !check.is_null() {
        answer["buildCheck"] = check;
    }
    if !warnings.is_empty() {
        answer["warnings"] = json!(warnings);
    }
    Ok(answer)
}
