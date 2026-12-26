use super::*;
use crate::service::{
    engine::Engines,
    fake_engine::{self, FakeEngine, How, When},
    store::{Place, TestHome},
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

/// A fake engine and, in place of the Docker CLI, a script. It writes each of its
/// command lines to `said`; `build` is what it does for one.
struct Here {
    home: TestHome,
    fake: FakeEngine,
    engine: Engine,
}
/// Tags the image `app` of the fake engine as if it had been built.
const BUILDS: &str = r#"
while [ "$1" != --tag ]; do shift; done
exec 3<>"/dev/tcp/127.0.0.1/${DOCKER_HOST##*:}"
printf 'POST /v1.44/images/app/tag?repo=%s&tag=%s HTTP/1.1\r\nHost: d\r\nContent-Length: 0\r\nConnection: close\r\n\r\n' \
    "${2%:*}" "${2##*:}" >&3
cat <&3 >/dev/null
"#;
impl Here {
    async fn new(label: &str, build: &str) -> Self {
        let (home, fake) = (TestHome::new(label), FakeEngine::start().await);
        let program = home.path.join("docker");
        let said = home.path.join("said");
        let script = format!(
            "#!/bin/bash\nprintf '%s\\n' \"$*\" >>{said:?}\n[ \"$2\" = version ] && exit 0\n\
             pwd >>{said:?}; ls -A >>{said:?}\n{build}\n"
        );
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let engines = Engines { program: program.into(), ..fake.engines() };
        let engine = engines.engine(&Place::Unix("/run/docker.sock".into())).unwrap();
        Self { home, fake, engine }
    }
    async fn choose(&self, source: &Source, cancel: &CancellationToken) -> Result<Chosen> {
        choose(&self.engine, source, &[], &[], cancel, None).await
    }
    fn said(&self) -> String {
        fs::read_to_string(self.home.path.join("said")).unwrap_or_default()
    }
    fn tags(&self) -> Vec<String> {
        self.fake.snapshot().tags
    }
}
fn reference(name: &str) -> Source {
    Source { reference: Some(name.into()), build: None }
}
fn build(home: &Path, secrets: &[&str]) -> Source {
    let secrets: Vec<String> = secrets.iter().map(|name| (*name).to_owned()).collect();
    Source {
        reference: None,
        build: Some(Build {
            context: home.join("src"),
            dockerfile: home.join("src/Dockerfile"),
            args: vec![("MODE".into(), "fast".into())],
            hidden: secrets.clone(),
            secrets,
        }),
    }
}

/// Requirement 13.2: only a Dockerfile of the user gets images.
#[tokio::test]
async fn an_image_that_is_not_there_is_not_downloaded() {
    let here = Here::new("i-absent", "").await;
    let never = CancellationToken::new();
    let app = here.choose(&reference("app"), &never).await.unwrap().image;
    assert!(app.has_command);

    let far = "example.test:5000/team/far";
    here.fake.registry(far, fake_engine::Image::default());
    assert!(look(&here.engine, &reference(far)).await.unwrap().is_none());
    let id = format!("sha256:{}", "0".repeat(64));
    for (name, helps) in [(far, true), (&id, false)] {
        let failure = here.choose(&reference(name), &never).await.err().unwrap();
        assert_eq!(failure.code, "notFound", "{name}");
        assert!(failure.message.contains(&format!("has no image {name}")), "{}", failure.message);
        // An ID names nothing in a registry.
        assert_eq!(failure.message.contains(&format!("docker pull {name}")), helps, "{}", failure.message);
        assert_eq!(failure.details.unwrap()["stage"], "build");
    }
    let changes: Vec<_> = here.fake.requests().into_iter().filter(|text| !text.starts_with("GET ")).collect();
    assert_eq!(changes, Vec::<String>::new());
}

/// Requirements 12.1, 12.13 and 12.17.
#[tokio::test]
async fn a_build_works_in_this_engine_alone_and_leaves_only_its_tag() {
    let here = Here::new("i-build", BUILDS).await;
    // A variable that every test has.
    let source = build(&here.home.path, &["HOME"]);
    let chosen = here.choose(&source, &CancellationToken::new()).await.unwrap();
    let temporary = chosen.temporary.unwrap();
    assert_eq!(here.engine.image(&temporary).await.unwrap().unwrap().id, chosen.image.id);
    assert_eq!(forget(&here.engine, &temporary, |_| true).await, None);
    assert_eq!(here.tags(), ["app:latest"]);
    let said = here.said();
    let lines: Vec<_> = said.lines().collect();
    assert_eq!(lines[0], "buildx version");
    let expected = format!(
        "buildx build --builder default --progress plain --file {0}/src/Dockerfile --build-arg MODE=fast --load \
         --provenance=false --sbom=false --label dev.hamn.build=1 --tag hamn.invalid/build:TOKEN \
         --secret id=HOME,env=HAMN_BUILD_SECRET_0 -- {0}/src",
        here.home.path.display()
    );
    let token = lines[1].split("hamn.invalid/build:").nth(1).unwrap().split(' ').next().unwrap();
    assert_eq!(lines[1].replace(token, "TOKEN"), expected);
    // Where it worked: empty, and gone.
    assert!(lines.len() == 3 && !Path::new(lines[2]).exists(), "{lines:?}");
}

/// `forget` gives the temporary tag to an empty image before it removes that. Another
/// build can have come to its tag, and somebody can have named an image so.
#[tokio::test]
async fn the_next_build_removes_the_empty_image_of_one_that_was_killed() {
    let here = Here::new("i-empty", BUILDS).await;
    let (source, never) = (build(&here.home.path, &[]), CancellationToken::new());
    let labels = [("dev.hamn.build".to_owned(), "1".to_owned())];
    let theirs = fake_engine::Image { labels: labels.into(), ..Default::default() };
    here.fake.image("hamn.invalid/build:theirs", theirs);
    let killed = here.choose(&source, &never).await.unwrap().temporary.unwrap();
    here.fake.fail("POST /images/create?fromSrc", 1, When::After, How::Hold);
    let is_empty = async || here.engine.image(&killed).await.unwrap().is_some_and(|image| image.is_empty_of_hamn);
    tokio::select! {
        left = forget(&here.engine, &killed, |_| false) => panic!("it was not held: {left:?}"),
        () = crate::service::wake::bench::until("the tag is on an empty image", is_empty) => {}
    }
    let next = here.choose(&source, &never).await.unwrap().temporary.unwrap();
    let mut tags = here.tags();
    tags.sort();
    let mut expected = ["app:latest", "hamn.invalid/build:theirs", &next];
    expected.sort();
    assert_eq!(tags, expected);
    assert_eq!(here.engine.labelled_images().await.unwrap().len(), 1, "an empty image without a name");
}

/// Requirements 12.11, 12.13 and 12.14.
#[tokio::test]
async fn a_failed_build_shows_its_end_without_a_secret() {
    let home = std::env::var("HOME").unwrap();
    let here = Here::new("i-fails", "echo \"used $HAMN_BUILD_SECRET_0 here\" >&2; echo 'ERROR: failed to solve: no such file' >&2; exit 1").await;
    let failure = here.choose(&build(&here.home.path, &["HOME"]), &CancellationToken::new()).await.err().unwrap();
    assert_eq!((failure.code.as_str(), failure.message.as_str()), ("operationFailed", "the image was not built: no such file"));
    let details = failure.details.unwrap();
    assert_eq!(details["output"], json!(["used [redacted] here", "ERROR: failed to solve: no such file"]));
    assert!(details["rolledBack"].is_null() && !details.to_string().contains(&home));

    let here = Here::new("i-names", BUILDS).await;
    let failure = here.choose(&build(&here.home.path, &["HOME", "HAMN_NO_SUCH"]), &CancellationToken::new()).await.err().unwrap();
    assert_eq!(failure.code, "invalidRequest");
    assert!(failure.message.ends_with("has no HAMN_NO_SUCH") && here.said().is_empty(), "{}", failure.message);
    let engines = Engines { program: "/no/such/docker".into(), ..here.fake.engines() };
    let none = engines.engine(&Place::Unix("/run/docker.sock".into())).unwrap();
    let failure = choose(&none, &build(&here.home.path, &[]), &[], &[], &CancellationToken::new(), None).await.err().unwrap();
    assert_eq!(failure.code, "cliUnavailable");
}

/// A definition keeps a secret that this environment has no more, and a file of the
/// build can hold the same value.
#[tokio::test]
async fn a_build_does_not_show_a_stored_secret() {
    let here = Here::new("i-stored", "echo 'uses kept-value here' >&2; exit 1").await;
    let (source, never) = (build(&here.home.path, &[]), CancellationToken::new());
    let secrets = [b"kept-value".to_vec()];
    let failure = choose(&here.engine, &source, &[], &secrets, &never, None).await.err().unwrap();
    assert_eq!(failure.details.unwrap()["output"], json!(["uses [redacted] here"]));
    let here = Here::new("i-stored-check", r#"echo '{"buildError":{"message":"bad kept-value"}}'; exit 1"#).await;
    let found = check(&here.engine, source.build.as_ref().unwrap(), &secrets, Duration::from_secs(30), &never).await;
    assert_eq!(found["error"]["message"], "bad [redacted]", "{found}");
}

/// Requirement 12.20, also when the engine says nothing any more, and when the build
/// has failed before the cancel.
#[tokio::test]
async fn a_cancelled_build_does_not_wait_for_its_tag() {
    for (label, script, code) in [("i-cancel-tag", "sleep 60", "cancelled"), ("i-late-tag", "exit 1", "operationFailed")] {
        let here = Here::new(label, script).await;
        let (cancel, source) = (CancellationToken::new(), build(&here.home.path, &[]));
        let (events, mut told) = tokio::sync::mpsc::channel(4096);
        let look = "GET /images/hamn.invalid/build:";
        let is_asked = || here.fake.requests().iter().any(|asked| asked.starts_with(look));
        here.fake.fail(look, 1, When::Before, How::Hold);
        let mut begun = std::time::Instant::now();
        let (failure, ()) = tokio::join!(choose(&here.engine, &source, &[], &[], &cancel, Some(&events)), async {
            crate::service::wake::bench::until("the build runs or its tag is looked for", async || {
                if code == "cancelled" { here.said().contains("--tag") } else { is_asked() }
            })
            .await;
            begun = std::time::Instant::now();
            cancel.cancel();
        });
        let took = begun.elapsed();
        assert!(is_asked());
        let failure = failure.err().unwrap();
        assert!(took < Duration::from_secs(5) && failure.code == code, "{took:?}: {}", failure.message);
        drop(events);
        let mut shown = String::new();
        while let Some(event) = told.recv().await {
            shown += &event.to_string();
        }
        assert!(shown.contains("the temporary tag hamn.invalid/build:") && shown.contains("may stay"), "{shown}");
    }
}

/// Requirement 12.13: what the engine says to the end of the temporary tag comes when
/// the output of the build is over.
#[tokio::test]
async fn a_temporary_tag_that_stays_is_told_without_a_secret() {
    let here = Here::new("i-tag-secret", "exit 1").await;
    let (source, never) = (build(&here.home.path, &[]), CancellationToken::new());
    let (events, mut told) = tokio::sync::mpsc::channel(4096);
    here.fake.fail("GET /images/hamn.invalid/build:", 1, When::Before, How::Status(500, "no kept-value here"));
    let chosen = choose(&here.engine, &source, &[], &[b"kept-value".to_vec()], &never, Some(&events)).await;
    assert!(chosen.is_err());
    drop(events);
    let mut shown = String::new();
    while let Some(event) = told.recv().await {
        shown += &event.to_string();
    }
    assert!(shown.contains("no [redacted] here") && !shown.contains("kept-value"), "{shown}");
}

/// Requirement 12.20: the child and what it started are gone within 5 s, also
/// one that does not listen to SIGTERM.
#[tokio::test]
async fn a_cancelled_build_ends_with_its_group() {
    let here = Here::new("i-cancel", "trap '' TERM; echo $$ >\"${0%/*}/pid\"; sleep 60 & wait; wait; sleep 60").await;
    let (cancel, source) = (CancellationToken::new(), build(&here.home.path, &[]));
    let pid = here.home.path.join("pid");
    let begun = std::cell::Cell::new(std::time::Instant::now());
    let (failure, ()) = tokio::join!(here.choose(&source, &cancel), async {
        crate::service::wake::bench::until("the build runs", async || fs::read_to_string(&pid).is_ok_and(|pid| pid.ends_with('\n'))).await;
        begun.set(std::time::Instant::now());
        cancel.cancel();
    });
    assert_eq!(failure.err().unwrap().code, "cancelled");
    assert!(begun.get().elapsed() < Duration::from_secs(5), "{:?}", begun.get().elapsed());
    let group: i32 = fs::read_to_string(&pid).unwrap().trim().parse().unwrap();
    crate::service::wake::bench::until("the group is gone", async || {
        // SAFETY: signal 0 only asks.
        unsafe { libc::kill(-group, 0) != 0 }
    })
    .await;
    assert!(here.tags().iter().all(|tag| !tag.starts_with("hamn")), "{:?}", here.tags());
}

/// Requirement 12.9.
#[tokio::test]
async fn a_check_tells_what_docker_finds_and_builds_nothing() {
    let here = Here::new("i-check", r#"echo '{"warnings":[],"buildError":{"message":"bad fast thing"}}'; exit 1"#).await;
    let source = build(&here.home.path, &[]);
    let found = check(&here.engine, source.build.as_ref().unwrap(), &[], Duration::from_secs(30), &CancellationToken::new()).await;
    assert_eq!((&found["checked"], &found["error"]["message"]), (&json!(true), &json!("bad [redacted] thing")));
    assert!(here.said().contains("--call check,format=json") && !here.said().contains("--tag"), "{}", here.said());
    assert!(!here.fake.requests().iter().any(|text| text.starts_with("POST")), "{:?}", here.fake.requests());
    let slow = Here::new("i-slow", "sleep 60").await;
    let found = check(&slow.engine, build(&slow.home.path, &[]).build.as_ref().unwrap(), &[], Duration::from_secs(2), &CancellationToken::new()).await;
    assert_eq!((&found["checked"], &found["reason"]), (&json!(false), &json!("the check did not end within 1 s")));
}
