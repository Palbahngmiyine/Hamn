//! What `vm apply`, `vm reset` and `vm delete` make, keep and remove, and the
//! data above all.
use super::app;
use super::engine::Engine;
use super::home::{DATA, Got, Home, Lab, clean_up, error};
use super::{REPOSITORY, Scenario, When, scenario};
use serde_json::{Value, json};
use std::fs;
use std::net::TcpStream;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        scenario("reset_delete/data_stays", When::Shared, reset_delete),
        scenario("reset_delete/without_the_image", When::Shared, reset_without_the_image),
        scenario("reset_delete/dry_run", When::Shared, dry_run),
        scenario("two_homes", When::Shared, two_homes),
        scenario("stop_signal_of_the_image", When::Shared, stop_signal_of_the_image),
    ]
}

/// The image of `app` with a line more, for one scenario.
struct Image<'a> {
    engine: &'a Engine,
    tag: String,
    id: String,
}
impl<'a> Image<'a> {
    fn new(lab: &'a Lab, label: &str, line: &str) -> Self {
        let tag = format!("{REPOSITORY}-{label}:{}", std::process::id());
        let id = app::load_with(&lab.engine, &tag, &format!("&changes={line}"));
        Self { engine: &lab.engine, tag, id }
    }
    /// A HOME whose service runs it, with data.
    fn home(&self, lab: &'a Lab, label: &str) -> Home<'a> {
        let home = Home::new(lab, label, "serve 80", true);
        home.define("web", "serve 80", true, DATA);
        let path = home.path.join("web.yaml");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(&lab.image));
        fs::write(&path, text.replace(&lab.image, &self.tag)).unwrap();
        home
    }
}
impl Drop for Image<'_> {
    fn drop(&mut self) {
        clean_up(|| {
            self.engine.change("DELETE", &format!("/images/{}", self.tag));
            Vec::new()
        });
    }
}

fn text(got: &str) -> Got {
    Got::Answer(200, got.into())
}
/// Warnings of an answer, as one text.
fn warnings(answer: &Value) -> String {
    answer["warnings"].to_string()
}

fn reset_delete(lab: &Lab) {
    let image = Image::new(lab, "volume", "VOLUME%20/scratch");
    let home = image.home(lab, "reset").started();
    let hash = home.hash().unwrap();
    let nameless = || {
        let container = home.engine.get(&format!("/containers/{}/json", home.container().id)).unwrap();
        let mounts = container["Mounts"].as_array().unwrap().clone();
        let mount = mounts.iter().find(|mount| mount["Destination"] == "/scratch").expect("the volume of the image");
        mount["Name"].as_str().unwrap().to_owned()
    };
    let is_there = |volume: &str| home.engine.get(&format!("/volumes/{volume}")).is_some();
    home.get("/store/a").start();
    home.get("/keep/b").start();
    let (first, scratch, data) = (home.container().id, nameless(), home.volumes());
    assert_eq!(data.len(), 1);

    home.done("reset");
    home.refused("after vm reset");
    assert_ne!(home.container().id, first);
    assert!(!is_there(&scratch) && home.volumes() == data);
    home.done("start");
    assert_eq!(home.get("/").start(), 1);
    assert_eq!(home.get("/stored"), text("a"));
    assert!(!matches!(home.get("/kept"), Got::Answer(200, _)), "a file outside of the data came back");

    let scratch = nameless();
    home.done("delete");
    home.refused("after vm delete");
    let left = |what: &str| home.engine.labelled(what, &hash);
    assert!(home.containers().is_empty() && left("/networks?").is_empty() && home.engine.tags(&hash).is_empty());
    assert!(home.units().is_empty() && !is_there(&scratch) && home.volumes() == data);
    let refused = error(home.vm("start"));
    assert_eq!(refused["code"], "notFound", "{refused}");

    let again = home.done("apply");
    assert!(warnings(&again).contains(&data[0]), "{again}");
    home.done("start");
    assert_eq!(home.get("/stored"), text("a"));

    // Somebody else has the data in a container, which needs not run.
    let copy = format!("hamn-lx-copy-{}", home.port);
    let body = json!({"Image": lab.image, "Cmd": ["/app"], "HostConfig": {"Binds": [format!("{}:/data", data[0])], "NetworkMode": "none"}});
    let (status, said) = home.engine.send(
        "POST",
        &format!("/containers/create?name={copy}"),
        "application/json",
        body.to_string().as_bytes(),
    );
    assert_eq!(status, 201, "{}", String::from_utf8_lossy(&said));
    let refused = home.vm("delete --purge");
    let is_kept = is_there(&data[0]);
    home.engine.change("DELETE", &format!("/containers/{copy}"));
    assert!(is_kept && refused["ok"] == false, "{refused}");
    home.refused("after a purge that failed");

    let gone = home.done("delete --purge");
    assert!(home.engine.remove_all_of(&hash).is_empty() && !is_there(&data[0]), "{gone}");
    assert!(!home.folder().exists() && home.units().is_empty() && !home.listens());
    let absent = home.done("delete --purge");
    assert_eq!(absent["alreadyAbsent"], true, "{absent}");
}

/// Neither the container nor the data goes when nothing can take the place of
/// the container.
fn reset_without_the_image(lab: &Lab) {
    let image = Image::new(lab, "gone", "LABEL%20of%3Dreset");
    let home = image.home(lab, "gone").started();
    home.get("/store/a").start();
    home.get("/keep/b").start();
    home.stopped("after vm stop");
    let (container, data) = (home.container().id, home.volumes());
    home.engine.change("DELETE", &format!("/images/{}?force=true", image.id));
    let refused = error(home.vm("reset"));
    assert!(refused["message"].as_str().unwrap().contains("vm apply"), "{refused}");
    assert_eq!((home.container().id, home.volumes()), (container, data));
    home.done("start");
    assert_eq!((home.get("/kept"), home.get("/stored")), (text("b"), text("a")));
}

fn dry_run(lab: &Lab) {
    let home = Home::new(lab, "dry", "serve 80", true);
    home.define("web", "serve 80", true, DATA);
    let told = home.done("apply --dry-run");
    assert_eq!((&told["action"], home.folder().exists()), (&json!("create"), false), "{told}");
    let home = home.started();
    home.get("/keep/b").start();

    home.define("web", "serve 80", true, &format!("{DATA}  env: {{A: b}}\n"));
    let stored = || fs::read_to_string(home.folder().join("config.yaml")).unwrap();
    let before = (home.containers(), home.volumes(), home.engine.tags(&home.hash().unwrap()), stored());
    let told = home.done("apply --dry-run");
    assert!(told["action"] == "configure" && warnings(&told).contains("lost"), "{told}");
    assert_eq!((home.containers(), home.volumes(), home.engine.tags(&home.hash().unwrap()), stored()), before);
    assert_eq!(home.get("/kept"), text("b"));
    // Without `--start` it does not end what runs.
    let refused = error(home.vm("apply"));
    assert_eq!(refused["code"], "conflict", "{refused}");
    home.stopped("after vm stop");
    let changed = home.done("apply");
    assert!(warnings(&changed).contains("lost"), "{changed}");
    home.done("start");
    assert_eq!(home.get("/").start(), 1);
}

/// The same name, the same definition, and nothing in common.
fn two_homes(lab: &Lab) {
    let homes = ["one", "two"].map(|label| {
        let home = Home::new(lab, label, "serve 80", true);
        home.define("web", "serve 80", true, DATA);
        let home = home.started();
        home.get(&format!("/store/{label}")).start();
        home
    });
    let [one, two] = &homes;
    assert_ne!(one.hash(), two.hash());
    let helpers = |home: &Home| home.engine.helper_tags(&home.hash().unwrap()).len();
    assert_eq!((helpers(one), helpers(two)), (1, 1));
    let first = one.hash().unwrap();
    // While it is open, nothing but a command for `one` could end this run.
    let held = TcpStream::connect(("127.0.0.1", two.port)).expect("the address is open");
    let start = two.get("/").start();
    one.done("reset");
    one.done("start");
    let (container, volumes) = (two.container(), two.volumes());
    assert_eq!((one.get("/stored"), two.get("/stored")), (text("one"), text("two")));
    one.done("delete --purge");
    assert_eq!((two.container(), two.volumes()), (container, volumes));
    assert_eq!((one.engine.helper_tags(&first).len(), helpers(two)), (0, 1));
    assert_eq!((two.get("/").start(), two.get("/stored")), (start, text("two")));
    drop(held);
    two.sleep_now();
    assert_eq!(two.get("/").start(), start + 1);
    assert_eq!(two.engine.tags(&two.hash().unwrap()).len(), 1);
}

/// Requirement 4.8: nothing in the definition names it.
fn stop_signal_of_the_image(lab: &Lab) {
    let image = Image::new(lab, "signal", "STOPSIGNAL%20SIGQUIT");
    let home = image.home(lab, "signal").started();
    let id = home.container().id;
    for (end, count) in [(&(|| home.sleep_now()) as &dyn Fn(), 1), (&|| home.stopped("after vm stop"), 2)] {
        home.get("/").start();
        end();
        let state = home.engine.get(&format!("/containers/{id}/json")).unwrap()["State"].take();
        assert_eq!(state["ExitCode"], 0, "{state}");
        let logs = home.done("logs").to_string();
        assert_eq!(logs.matches("told to end by signal 3").count(), count, "{logs}");
    }
}
