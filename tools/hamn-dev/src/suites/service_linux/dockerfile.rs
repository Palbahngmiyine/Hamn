//! A service whose image comes from a Dockerfile, from the first look at the
//! definition to its removal.
//!
//! The build is one of the real engine, but a stand-in takes the place of buildx,
//! the plugin of the Docker CLI: this program, which gives the build to the older
//! builder of the engine. So the suite runs without the plugin. That Docker's own
//! understands what Hamn asks for is for `service::image::live`.
use super::home::{Begun, DATA, Got, Home, Lab, clean_up, data, error, run};
use super::{Scenario, When, scenario};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitCode};

pub const FIXTURE: &str = "service-linux-buildx";

pub(super) fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("dockerfile/whole_way", When::Shared, whole_way),
        scenario("dockerfile/without_buildx", When::Shared, without_buildx),
    ]
}

/// `docker buildx`: its version, a check that finds nothing, and `build`.
pub fn buildx(_: &str, arguments: &[String]) -> ExitCode {
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let options = match words[..] {
        ["docker-cli-plugin-metadata"] => {
            println!("{}", json!({"SchemaVersion": "0.1.0", "Vendor": "hamn-dev", "Version": "0"}));
            return ExitCode::SUCCESS;
        }
        ["buildx", "version"] => return ExitCode::SUCCESS,
        ["buildx", "build", ref options @ ..] => options,
        _ => return ExitCode::from(64),
    };
    let mut build = Command::new("docker");
    build.env("DOCKER_BUILDKIT", "0").arg("build");
    let mut options = options.iter();
    while let Some(option) = options.next() {
        match *option {
            "--call" => {
                println!("{}", json!({"warnings": []}));
                return ExitCode::SUCCESS;
            }
            "--builder" | "--progress" => drop(options.next()),
            "--load" | "--provenance=false" | "--sbom=false" => {}
            other => drop(build.arg(other)),
        }
    }
    eprintln!("docker build: {}", build.exec());
    ExitCode::FAILURE
}

/// The older builder leaves an image without a name for each line. All of them
/// have a label with the number of this process, by which the end removes them.
struct Steps<'a>(&'a Lab);
fn label() -> String {
    format!("hamn-lx-build={}", std::process::id())
}
impl Steps<'_> {
    fn remove(&self) -> Vec<String> {
        let list = || {
            let list = format!("/images/json?all=true&filters=%7B%22label%22%3A%5B%22{}%22%5D%7D", label());
            let images = self.0.engine.get(&list).expect("a list");
            let ids = images.as_array().into_iter().flatten().filter_map(|image| image["Id"].as_str());
            ids.map(str::to_owned).collect::<Vec<String>>()
        };
        for id in list() {
            self.0.engine.change("DELETE", &format!("/images/{id}?force=true"));
        }
        list()
    }
}
impl Drop for Steps<'_> {
    fn drop(&mut self) {
        clean_up(|| self.remove());
    }
}

/// A HOME whose service is built from its folder `source`.
fn project<'a>(lab: &'a Lab, label: &str) -> Home<'a> {
    let home = Home::new(lab, label, "serve 80", true);
    home.define("web", "serve 80", true, &format!("{DATA}  env: {{LX_VALUE: one}}\n"));
    home.edit(&format!("reference: \"{}\"", lab.image), "build: {context: source, args: {VALUE: first}}");
    fs::create_dir(home.path.join("source")).unwrap();
    write(&home, "note");
    fs::write(home.path.join("source/note"), "image-").unwrap();
    home
}
/// The Dockerfile, which copies `file`.
fn write(home: &Home, file: &str) {
    let text = format!("FROM {}\nLABEL {}\nARG VALUE\nENV BUILT=$VALUE\nCOPY {file} /kept\n", home.lab.image, label());
    fs::write(home.path.join("source/Dockerfile"), text).unwrap();
}
fn begin(home: &Home, options: &[&str]) -> Begun {
    home.begin_apply_with(options, &[("HAMN_DEV_FIXTURE", FIXTURE)])
}
fn has(text: &str) -> Got {
    Got::Answer(200, text.to_owned())
}
fn warnings(answer: &Value) -> String {
    answer["warnings"].to_string()
}
/// What answers: the values of the build and of the definition, the file of the
/// image with what was written to it, and the data.
fn answers(home: &Home) -> [Got; 4] {
    ["/env/BUILT", "/env/LX_VALUE", "/kept", "/stored"].map(|path| home.get(path))
}

fn whole_way(lab: &Lab) {
    // Goes after the service, which uses the last of them.
    let _steps = Steps(lab);
    let home = project(lab, "build");
    let plugins = home.path.join(".docker/cli-plugins");
    fs::create_dir_all(&plugins).unwrap();
    symlink(std::env::current_exe().unwrap(), plugins.join("docker-buildx")).unwrap();
    let start = |home: &Home| begin(home, &["--start"]).end();

    let told = data(begin(&home, &["--dry-run"]).end());
    assert_eq!((&told["action"], &told["buildCheck"]["checked"]), (&json!("create"), &json!(true)), "{told}");
    assert!(told["image"]["id"].is_null() && !home.folder().exists(), "{told}");
    let made = data(start(&home));
    assert_eq!((&made["action"], &made["started"]), (&json!("create"), &json!(true)), "{made}");
    assert_eq!(home.get("/").start(), 1);
    home.get("/keep/written").start();
    home.get("/store/data").start();
    let first = [has("first"), has("one"), has("image-written"), has("data")];
    assert_eq!(answers(&home), first);
    let there = home.container().id;
    let id = home.done("status")["image"]["id"].as_str().unwrap().to_owned();
    // No name of the build stays.
    let image = home.engine.get(&format!("/images/{id}/json")).unwrap();
    assert_eq!(image["RepoTags"].as_array().map(Vec::len), Some(1), "{image}");

    // The same files again, which the builder knows.
    let same = data(start(&home));
    assert_eq!((&same["action"], &same["started"]), (&json!("none"), &json!(false)), "{same}");
    let told = data(begin(&home, &["--dry-run"]).end());
    assert_eq!((&told["action"], &told["changes"]), (&json!("unknown"), &json!([])), "{told}");

    // A build that fails, while the service answers on.
    let client = home.client("/wait/5");
    write(&home, "no-such-file");
    let failure = error(start(&home));
    let details = &failure["details"];
    assert_eq!((&details["stage"], &details["rolledBack"]), (&json!("build"), &Value::Null), "{failure}");
    assert!(details["output"].to_string().contains("no-such-file"), "{failure}");
    assert_eq!((client.join().unwrap().start(), home.container().id), (1, there.clone()));
    write(&home, "note");

    // A port that the service does not open: back, with its files.
    home.edit("port: 80\n", "port: 81\n");
    let failure = error(start(&home));
    let details = &failure["details"];
    assert_eq!((&details["stage"], &details["rolledBack"]), (&json!("start"), &json!(true)), "{failure}");
    assert_eq!((&details["waitedForPort"], &details["listening"]), (&json!(81), &json!([80])), "{failure}");
    assert_eq!((home.container().id, answers(&home)), (there.clone(), first));
    home.edit("port: 81\n", "port: 80\n");

    // Another environment and other sources: a new container each, and the data.
    home.edit("LX_VALUE: one", "LX_VALUE: two");
    let changed = data(start(&home));
    assert_eq!(changed["changes"], json!([{"key": "env", "names": ["LX_VALUE"]}]), "{changed}");
    assert!(warnings(&changed).contains("env changed, so the container is a new one"), "{changed}");
    assert_eq!(answers(&home), [has("first"), has("two"), has("image-"), has("data")]);
    fs::write(home.path.join("source/note"), "next-").unwrap();
    home.edit("VALUE: first", "VALUE: second");
    let changed = data(start(&home));
    assert!(warnings(&changed).contains("the image changed, so the container is a new one"), "{changed}");
    let second = [has("second"), has("two"), has("next-"), has("data")];
    assert_eq!(answers(&home), second);
    assert!(home.engine.get(&format!("/images/{id}/json")).is_none(), "the image that nothing uses is left");

    home.get("/keep/written").start();
    home.done("reset");
    home.refused("after vm reset");
    home.done("start");
    assert_eq!(answers(&home), second);
    home.done("delete");
    home.refused("after vm delete");
    let hash = home.hash().unwrap();
    assert!(home.containers().is_empty() && home.engine.tags(&hash).is_empty() && home.volumes().len() == 1);
    data(start(&home));
    assert_eq!(answers(&home), second);
    home.done("delete --purge");
    assert!(home.engine.remove_all_of(&hash).is_empty() && !home.folder().exists());
}

/// What is missing is named, before anything is made. The rest of a dry run needs
/// no build.
fn without_buildx(lab: &Lab) {
    if run("docker", &["buildx", "version"]).status.success() {
        eprintln!("dockerfile/without_buildx: this computer has buildx, so there is nothing to see");
        return;
    }
    let home = project(lab, "nobuildx");
    let told = data(home.begin_apply(&["--dry-run"]).end());
    assert_eq!((&told["action"], &told["buildCheck"]["checked"]), (&json!("create"), &json!(false)), "{told}");
    assert!(told["buildCheck"]["reason"].as_str().unwrap().contains("buildx plugin"), "{told}");
    let failure = error(home.begin_apply(&["--start"]).end());
    assert_eq!((&failure["code"], &failure["details"]["stage"]), (&json!("cliUnavailable"), &json!("build")), "{failure}");
    assert!(!home.folder().exists(), "{failure}");
}
