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
    fn service(&self) -> Service<'_> {
        self.home.store.service("web").unwrap()
    }
    async fn choose(&self, source: &Source, cancel: &CancellationToken) -> Result<Chosen> {
        choose(&self.engine, self.service(), source, cancel, None).await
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

#[tokio::test]
async fn an_image_that_is_there_is_not_pulled_and_one_that_is_not_is() {
    let here = Here::new("i-pull", "").await;
    let never = CancellationToken::new();
    let app = here.choose(&reference("app"), &never).await.unwrap().image;
    let pulls = || here.fake.requests().iter().filter(|text| text.contains("/images/create")).cloned().collect::<Vec<_>>();
    assert!(pulls().is_empty() && app.has_command);
    assert!(here.tags().contains(&here.service().names().image_tag(&app.id).unwrap()));

    let far = fake_engine::Image { has_command: false, ..Default::default() };
    here.fake.registry("example.test:5000/team/far", far);
    assert!(look(&here.engine, &reference("example.test:5000/team/far")).await.unwrap().is_none());
    let far = here.choose(&reference("example.test:5000/team/far"), &never).await.unwrap().image;
    assert!(!far.has_command);
    // Without a tag the engine would get every one of them.
    assert_eq!(pulls(), ["POST /images/create?fromImage=example.test%3A5000%2Fteam%2Ffar&tag=latest&platform="]);
    assert!(here.tags().contains(&"example.test:5000/team/far:latest".to_owned()), "it stays the user's");

    let failure = here.choose(&reference("nobody/has:1"), &never).await.err().unwrap();
    assert_eq!(failure.code, "notFound");
    assert!(failure.message.contains("docker login") && failure.message.contains("docker pull"), "{}", failure.message);
    assert_eq!(failure.details.unwrap()["stage"], "build");
    let id = format!("sha256:{}", "0".repeat(64));
    let before = pulls().len();
    assert_eq!(here.choose(&reference(&id), &never).await.err().unwrap().code, "notFound");
    assert_eq!(pulls().len(), before);
}

/// The engine says 200 first and what failed later.
#[tokio::test]
async fn a_pull_that_fails_or_is_cancelled_says_so() {
    let here = Here::new("i-late", "").await;
    let broken = br#"{"status":"Pulling"}
{"errorDetail":{"message":"no space left on device"},"error":"no space left on device"}
"#;
    here.fake.fail("POST /images/create", 1, When::Before, How::Answer(broken.to_vec()));
    let never = CancellationToken::new();
    let failure = here.choose(&reference("far"), &never).await.err().unwrap();
    assert_eq!(failure.code, "operationFailed");
    assert!(failure.message.contains("no space left on device"), "{}", failure.message);

    here.fake.fail("POST /images/create", 1, When::Before, How::Hold);
    let cancel = CancellationToken::new();
    let source = reference("far");
    let (failure, ()) = tokio::join!(here.choose(&source, &cancel), async {
        crate::service::wake::bench::until("the pull has begun", async || {
            here.fake.requests().iter().filter(|text| text.contains("/images/create")).count() == 2
        })
        .await;
        cancel.cancel();
    });
    assert_eq!(failure.err().unwrap().code, "cancelled");
}

/// Requirements 12.1, 12.13 and 12.17.
#[tokio::test]
async fn a_build_works_in_this_engine_alone_and_leaves_only_the_tag_of_the_service() {
    let here = Here::new("i-build", BUILDS).await;
    // A variable that every test has.
    let source = build(&here.home.path, &["HOME"]);
    let chosen = here.choose(&source, &CancellationToken::new()).await.unwrap();
    assert!(chosen.warning.is_none());
    let tag = here.service().names().image_tag(&chosen.image.id).unwrap();
    assert!(here.tags().contains(&tag) && here.tags().contains(&"app:latest".to_owned()), "{:?}", here.tags());
    assert!(!here.tags().iter().any(|tag| tag.starts_with("hamn.invalid")), "{:?}", here.tags());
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
    let failure = choose(&none, here.service(), &build(&here.home.path, &[]), &CancellationToken::new(), None).await.err().unwrap();
    assert_eq!(failure.code, "cliUnavailable");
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
    let found = check(&here.engine, source.build.as_ref().unwrap(), Duration::from_secs(30), &CancellationToken::new()).await;
    assert_eq!((&found["checked"], &found["error"]["message"]), (&json!(true), &json!("bad [redacted] thing")));
    assert!(here.said().contains("--call check,format=json") && !here.said().contains("--tag"), "{}", here.said());
    assert!(!here.fake.requests().iter().any(|text| text.starts_with("POST")), "{:?}", here.fake.requests());
    let slow = Here::new("i-slow", "sleep 60").await;
    let found = check(&slow.engine, build(&slow.home.path, &[]).build.as_ref().unwrap(), Duration::from_secs(2), &CancellationToken::new()).await;
    assert_eq!((&found["checked"], &found["reason"]), (&json!(false), &json!("the check did not end within 1 s")));
}
