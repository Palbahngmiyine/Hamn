//! Builds with Docker's own buildx, whose words and answers the other tests take
//! for granted. The variables are those of `engine_live.rs`; the Docker CLI on
//! PATH has the plugin. The images are removed, the builder's cache is not.
use super::*;
use crate::service::{
    engine::Engines,
    store::{Place, TestHome},
    wake::bench::until,
};
use std::{fs, path::Path};

/// Its value is hidden in what is told, and `FROM` has it as well.
const IMAGE: &str = "HAMN_ENGINE_TEST_IMAGE";

/// One that has the secret `IMAGE` and the argument `MODE` in its build.
fn source(home: &Path, text: &str) -> Source {
    let folder = home.join("src");
    fs::create_dir_all(&folder).unwrap();
    let image = std::env::var(IMAGE).unwrap_or_else(|_| panic!("{IMAGE} is not set"));
    fs::write(folder.join("Dockerfile"), format!("FROM {image}\nARG MODE\n{text}\n")).unwrap();
    let build = Build {
        dockerfile: folder.join("Dockerfile"),
        context: folder,
        args: vec![("MODE".into(), "fast".into())],
        hidden: vec![IMAGE.into()],
        secrets: vec![IMAGE.into()],
    };
    Source { reference: None, build: Some(build) }
}
async fn is_there(engine: &Engine, tag: &str) -> bool {
    engine.image(tag).await.unwrap().is_some()
}

#[tokio::test]
#[ignore = "run with a Docker Engine and buildx by hand: it builds images in it and removes them again"]
async fn docker_builds_what_hamn_asks_for() {
    let engine = engine("docker".as_ref());
    builds("i-live", &engine, &Windows::default()).await;
}
/// The command line and the environment that Hamn gives a build in a distribution
/// of WSL, in this Linux: what plays `wsl.exe` here only runs the command.
#[tokio::test]
#[ignore = "run with a Docker Engine and buildx by hand: it builds images in it and removes them again"]
async fn docker_builds_what_hamn_asks_for_through_wsl() {
    use std::os::unix::fs::PermissionsExt;
    let home = TestHome::new("i-live-cli");
    let program = home.path.join("wsl");
    // `WSLENV` of the user could hand such ones over.
    let script = "#!/bin/sh\nshift 3\nexport DOCKER_CONTEXT=none BUILDX_BUILDER=none\nexec \"$@\"\n";
    fs::write(&program, script).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
    let mut engine = engine(program.as_ref());
    let Some(Place::Unix(socket)) = engine.place.take() else { panic!("no socket") };
    engine.place = Some(Place::Wsl { distribution: "Ubuntu".into(), socket });
    let (_installed, windows) = crate::service::wsl::tests::Installed::new(&[("Ubuntu", 2)]);
    builds("i-live-wsl", &engine, &windows).await;
}
fn engine(program: &std::ffi::OsStr) -> Engine {
    let socket = std::env::var("HAMN_ENGINE_TEST_SOCKET").expect("HAMN_ENGINE_TEST_SOCKET is not set");
    Engines { program: program.into(), ..Default::default() }.engine(&Place::Unix(socket)).unwrap()
}
/// One at a time: both build the same image, and look for tags in the whole engine.
static ALONE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
async fn builds(label: &str, engine: &Engine, windows: &Windows) {
    let _alone = ALONE.lock().await;
    let home = TestHome::new(label);
    let never = CancellationToken::new();
    let mount = format!("RUN --mount=type=secret,id={IMAGE}");

    // The same files give the same image, and the last tag takes it along.
    let good = source(&home.path, &format!("{mount} test -s /run/secrets/{IMAGE} && test $MODE = fast\nCMD [\"/bin/sh\"]"));
    let first = choose(engine, windows, &good, &[], &[], &never, None).await.unwrap();
    let recorded = [Ours { id: first.image.id.clone(), tag: first.temporary.clone().unwrap() }];
    let again = choose(engine, windows, &good, &recorded, &[], &never, None).await.unwrap();
    assert_eq!(first.image.id, again.image.id);
    assert!(first.image.has_command);
    for chosen in [first, again] {
        let tag = chosen.temporary.unwrap();
        assert!(chosen.is_ours && is_there(engine, &tag).await);
        assert_eq!(forget(engine, &tag, |_| chosen.is_ours).await, None);
        assert!(!is_there(engine, &tag).await);
    }
    assert!(!is_there(engine, &recorded[0].id).await);

    // One that the user built without a name is not Hamn's, though it is the same.
    let theirs = choose(engine, windows, &good, &[], &[], &never, None).await.unwrap();
    assert_eq!(forget(engine, &theirs.temporary.unwrap(), |_| false).await, None);
    let chosen = choose(engine, windows, &good, &[], &[], &never, None).await.unwrap();
    assert!(!chosen.is_ours && chosen.image.id == theirs.image.id);
    let tag = chosen.temporary.unwrap();
    assert_eq!(forget(engine, &tag, |_| chosen.is_ours).await, None);
    assert!(!is_there(engine, &tag).await && is_there(engine, &chosen.image.id).await);
    engine.tag(&chosen.image.id, &tag).await.unwrap();
    engine.untag(&tag).await.unwrap();
    assert!(!is_there(engine, &chosen.image.id).await);

    let broken = source(&home.path, &format!("{mount} echo \"used $(cat /run/secrets/{IMAGE})\"; exit 7"));
    let failure = choose(engine, windows, &broken, &[], &[], &never, None).await.err().unwrap();
    assert_eq!(failure.code, "operationFailed");
    assert!(failure.message.contains("exit code: 7"), "{}", failure.message);
    let output = failure.details.unwrap()["output"].to_string();
    assert!(output.contains("used [redacted]") && !output.contains(&std::env::var(IMAGE).unwrap()), "{output}");

    // A cancel in the middle of a step.
    let (cancel, (events, mut told)) = (CancellationToken::new(), tokio::sync::mpsc::channel(4096));
    let slow = source(&home.path, "RUN echo begun-$MODE; sleep 300");
    let begun = std::cell::Cell::new(Instant::now());
    let (ended, ()) = tokio::join!(choose(engine, windows, &slow, &[], &[], &cancel, Some(&events)), async {
        // The command line of the step has the name of the argument.
        while !told.recv().await.expect("a build that goes on").to_string().contains("begun-fast") {}
        begun.set(Instant::now());
        cancel.cancel();
    });
    assert_eq!(ended.err().unwrap().code, "cancelled");
    assert!(begun.get().elapsed() < Duration::from_secs(5), "{:?}", begun.get().elapsed());

    let odd = source(&home.path, "RUN no-such-program\nCMD true");
    let found = check(engine, windows, odd.build.as_ref().unwrap(), &[], Duration::from_secs(30), &never).await;
    assert_eq!(found["checked"], json!(true), "{found}");
    assert!(found.to_string().contains("JSONArgsRecommended"), "{found}");
    until("no build has left a tag", async || {
        let tags = engine.tags("hamn.invalid/build").await;
        tags.unwrap().is_empty()
    })
    .await;
}
