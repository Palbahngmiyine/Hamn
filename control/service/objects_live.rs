//! Objects and the owner of data with a real engine, whose rules the other
//! tests take for granted. `HAMN_ENGINE_TEST_SOCKET` is its socket;
//! `HAMN_ENGINE_TEST_IMAGE` an image in it whose `/bin/sh` has `id`, `stat` and
//! `sleep`; `HAMN_HELPER_TEST_IMAGE` the connection helper in it. Nothing is
//! pulled. Everything has the labels of a home of its own and is removed, also
//! after a failure.
use super::*;
use crate::service::{
    clock,
    engine::Engines,
    store::{Place, TestHome},
    wake::bench::until,
};
use bollard::{
    models::{ContainerConfig, NetworkDisconnectRequest},
    query_parameters::{CommitContainerOptions, PruneContainersOptions, PruneNetworksOptions, RenameContainerOptions},
};
use std::{cell::RefCell, rc::Rc};

const DATA: &str = "\ndata: {mountPoint: /data, sizeGiB: 1}";
const PASSWD: &str = "root:x:0:0::/:/bin/sh\ntoor:x:0:0::/:/bin/sh\napp:x:4444:4445::/:/bin/sh\n";

struct Live {
    home: TestHome,
    site: Site,
    base: String,
    tags: RefCell<Vec<String>>,
}
/// What `/data` or a link is in an image.
enum There {
    Folder(u64, u64),
    File(&'static str),
    Link(&'static str),
}
impl Live {
    /// Runs `test` and leaves nothing behind.
    async fn run<T: Future<Output = ()> + 'static>(label: &str, test: impl FnOnce(Rc<Self>) -> T) {
        let variable = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
        let engine = Engines::default().engine(&Place::Unix(variable("HAMN_ENGINE_TEST_SOCKET"))).unwrap();
        let described = engine.describe().await.unwrap();
        println!("engine {} {:?}", described.version.version, described.info);
        let helper = engine.image(&variable("HAMN_HELPER_TEST_IMAGE")).await.unwrap().expect("the helper image").id;
        let kernel = probe::Kernel { boot_id: clock::boot().unwrap(), here: true };
        let live = Rc::new(Self {
            home: TestHome::new(label),
            site: Site { engine, described, helper, kernel },
            base: variable("HAMN_ENGINE_TEST_IMAGE"),
            tags: RefCell::default(),
        });
        let local = tokio::task::LocalSet::new();
        let test = local.spawn_local(test(live.clone()));
        let result = local.run_until(test).await;
        live.clear().await;
        result.unwrap();
    }
    async fn clear(&self) {
        let (engine, label) = (&self.site.engine, self.home.store.home.label());
        for container in engine.containers(&label).await.unwrap() {
            engine.remove(&container.id).await.unwrap();
        }
        for network in engine.networks(Some(&label)).await.unwrap() {
            engine.remove_network(&network.id).await.unwrap();
        }
        for service in self.home.store.services().unwrap() {
            engine.remove_volume(&self.service(&service).names().name(&Object::Volume)).await.unwrap();
        }
        for tag in self.tags.take() {
            engine.untag(&tag).await.unwrap();
        }
    }
    fn service<'a>(&'a self, name: &'a str) -> Service<'a> {
        self.home.store.service(name).unwrap()
    }
    /// An image of the base with these files that declares a volume, and nothing
    /// of it runs before.
    async fn image(
        &self,
        name: &str,
        user: &str,
        files: &[(&str, There)],
        declared: &str,
        entrypoint: &[&str],
    ) -> String {
        let engine = &self.site.engine;
        let body = ContainerCreateBody {
            image: Some(self.base.clone()),
            entrypoint: Some(vec!["/bin/sh".into()]),
            labels: Some(labels(self.service("image"), &Object::ProbeReader)),
            host_config: Some(HostConfig { network_mode: Some("none".into()), ..HostConfig::default() }),
            ..ContainerCreateBody::default()
        };
        let (id, _) = engine
            .create(&format!("{}-{name}", self.service("image").names().name(&Object::ProbeReader)), body)
            .await
            .unwrap();
        let mut tar = tar::Builder::new(Vec::new());
        let known = [("etc/passwd", There::File(PASSWD)), ("etc/group", There::File("root:x:0:\nother:x:77:\n"))];
        for (path, there) in known.iter().chain(files) {
            let mut head = tar::Header::new_gnu();
            head.set_mode(0o755);
            head.set_size(0);
            match there {
                There::Folder(user, group) => {
                    head.set_entry_type(tar::EntryType::Directory);
                    head.set_uid(*user);
                    head.set_gid(*group);
                    tar.append_data(&mut head, path, &[][..]).unwrap();
                }
                There::File(text) => {
                    head.set_size(text.len() as u64);
                    tar.append_data(&mut head, path, text.as_bytes()).unwrap();
                }
                There::Link(target) => {
                    head.set_entry_type(tar::EntryType::Symlink);
                    tar.append_link(&mut head, path, target).unwrap();
                }
            }
        }
        engine.put_archive(&id, "/", tar.into_inner().unwrap(), false).await.unwrap();
        let repo = format!("hamn-live/{}", self.home.store.home);
        let config = ContainerConfig {
            user: Some(user.into()),
            entrypoint: Some(entrypoint.iter().map(|word| (*word).to_owned()).collect()),
            volumes: Some(vec![declared.into()]),
            labels: Some(HashMap::new()),
            ..ContainerConfig::default()
        };
        let options = CommitContainerOptions {
            container: Some(id.clone()),
            repo: Some(repo.clone()),
            tag: Some(name.into()),
            ..CommitContainerOptions::default()
        };
        engine.docker().commit_container(options, config).await.unwrap();
        engine.remove(&id).await.unwrap();
        let tag = format!("{repo}:{name}");
        let image = engine.image(&tag).await.unwrap().unwrap().id;
        self.tags.borrow_mut().push(tag);
        image
    }
    /// Records and tag, as a registration makes them before the container.
    async fn register(&self, name: &str, image: &str, lines: &str) -> Spec {
        let config = format!("{}{lines}\n", TestHome::CONFIG.trim_end());
        let begin = config.find("sha256:").unwrap();
        let config = config.replace(&config[begin..begin + 71], image);
        self.home.add(name, &config);
        let (service, engine) = (self.service(name), &self.site.engine);
        let id = self.site.described.id.clone();
        service.update_holdings(|holdings| holdings.engine_id = id).unwrap();
        let spec = service.spec().unwrap().unwrap();
        let tag = service.names().image_tag(&spec.image_id).unwrap();
        engine.tag(image, &tag).await.unwrap();
        self.tags.borrow_mut().push(tag);
        spec
    }
    /// Starts it and waits for its end.
    async fn ends(&self, id: &str) -> i64 {
        let engine = &self.site.engine;
        engine.start(id).await.unwrap();
        until("its end", async || !engine.container(id).await.unwrap().unwrap().running).await;
        engine.container(id).await.unwrap().unwrap().exit_code
    }
    fn only_ours(&self) -> Option<HashMap<String, Vec<String>>> {
        Some(HashMap::from([("label".into(), vec![self.home.store.home.label()])]))
    }
}

#[tokio::test]
#[ignore = "run with a Docker Engine by hand: it makes containers, networks, volumes and images in it and removes them again"]
async fn objects() {
    Live::run("live-o", |live| async move { life(&live).await }).await;
}
async fn life(live: &Live) {
    let (site, engine) = (&live.site, &live.site.engine);
    // It ends with the number of its starts, as the data has it.
    let script = "echo x >>/data/file; exit $(wc -l </data/file)";
    let image = live.image("life", "", &[], "/cache", &["/bin/sh", "-c", script]).await;
    let mut spec = live.register("web", &image, DATA).await;
    let web = live.service("web");
    let (network, volume) = (web.names().name(&Object::Network), web.names().name(&Object::Volume));
    let holdings = || web.holdings().unwrap().unwrap();
    let there = async |volume: &str| engine.volume(volume).await.unwrap().is_some();

    // More CPUs than there are (15-64).
    spec.wanted.cpus = 512;
    assert_eq!(register_volume(engine, web, 1).await.unwrap(), Volume::New);
    let first = create(site, web, &spec).await.unwrap();
    let cpus = site.described.info.abilities.cpus;
    assert_eq!(first.limits.nano_cpus, i64::from(cpus) * 1_000_000_000);
    assert!(holdings().not_applied.contains(&("cpus".into(), Some(cpus.to_string()))), "{:?}", holdings().not_applied);
    assert!(
        first.volumes.contains(&(volume.clone(), "/data".into())) && first.volumes.len() == 2,
        "{:?}",
        first.volumes
    );

    // Made and not recorded (15-14).
    let known = holdings();
    web.update_holdings(|holdings| {
        (holdings.volume, holdings.network_id) = (None, None);
        holdings.containers.clear();
    })
    .unwrap();
    assert_eq!(ensure(site, web, &spec).await.unwrap_err().code, "conflict");
    assert_eq!(register_volume(engine, web, 1).await.unwrap(), Volume::Adopted);
    assert_eq!(ensure(site, web, &spec).await.unwrap().id, first.id);
    assert_eq!(serde_json::to_value(holdings()).unwrap(), serde_json::to_value(&known).unwrap());
    assert_eq!(live.ends(&first.id).await, 1);

    // Its network pruned, and its entry in it gone (15-17, 15-65).
    let old = holdings().network_id.unwrap();
    let options = PruneNetworksOptions { filters: live.only_ours() };
    let pruned = engine.docker().prune_networks(Some(options)).await.unwrap();
    assert_eq!(pruned.networks_deleted.unwrap(), [network.as_str()]);
    let again = ensure(site, web, &spec).await.unwrap();
    assert_eq!(again.id, first.id);
    assert!(holdings().network_id.unwrap() != old && holdings().root_disk_lost_ms.is_none());
    let entry = NetworkDisconnectRequest { container: first.id.clone(), force: Some(true) };
    engine.docker().disconnect_network(&network, entry).await.unwrap();
    assert!(engine.container(&first.id).await.unwrap().unwrap().networks.is_empty());
    assert!(ensure(site, web, &spec).await.unwrap().networks.contains_key(&network));

    // Another name (15-69).
    let options = RenameContainerOptions { name: format!("{}-renamed", first.name) };
    engine.docker().rename_container(&first.id, options).await.unwrap();
    assert_eq!(ensure(site, web, &spec).await.unwrap().id, first.id);

    // `docker container prune`, whose volume without a name stays (15-16, 15-66).
    let nameless = holdings().containers["7"].anonymous_volumes.clone();
    assert!(nameless.len() == 1 && there(&nameless[0]).await);
    let options = PruneContainersOptions { filters: live.only_ours() };
    let pruned = engine.docker().prune_containers(Some(options)).await.unwrap();
    assert_eq!(pruned.containers_deleted.unwrap(), [first.id.as_str()]);
    assert!(there(&nameless[0]).await);
    let second = ensure(site, web, &spec).await.unwrap();
    assert!(second.id != first.id && holdings().root_disk_lost_ms.is_some());
    assert!(!there(&nameless[0]).await);
    assert_eq!(live.ends(&second.id).await, 2, "the data is another");

    // A copy with our labels runs with the data (15-69, 15-70).
    let mut body = body(web, &spec, &Limits { memory: 64 << 20, memory_swap: 64 << 20, nano_cpus: None });
    body.entrypoint = Some(vec!["/bin/sleep".into(), "600".into()]);
    body.host_config.as_mut().unwrap().network_mode = Some("none".into());
    body.networking_config = None;
    let name = format!("{}-copy", second.name);
    let (copy, _) = engine.create(&name, body).await.unwrap();
    engine.start(&copy).await.unwrap();
    let failure = ensure(site, web, &spec).await.unwrap_err();
    assert!(failure.code == "conflict" && failure.message.contains(&name), "{}", failure.message);
    let numbers = [spec.number.clone()];
    quiet(engine, web, &numbers, Probes::Remove, GRACE, Duration::from_secs(20)).await.unwrap();
    remove_all(engine, web, false, &mut Vec::new()).await.unwrap();
    assert!(engine.container(&copy).await.unwrap().unwrap().running);
    assert!(engine.container(&second.id).await.unwrap().is_none());
    engine.remove(&copy).await.unwrap();

    // Without its image, and then without its data (15-19, 15-20).
    let third = create(site, web, &spec).await.unwrap();
    engine.remove(&third.id).await.unwrap();
    let tags = live.tags.take();
    for tag in &tags {
        engine.untag(tag).await.unwrap();
    }
    let failure = ensure(site, web, &spec).await.unwrap_err();
    assert!(failure.code == "operationFailed" && failure.message.contains("vm apply"), "{}", failure.message);
    engine.remove_volume(&volume).await.unwrap();
    let failure = ensure(site, web, &spec).await.unwrap_err();
    println!("{}", failure.message);
    assert!(failure.code == "operationFailed" && failure.message.contains(&volume), "{}", failure.message);
    assert!(!there(&volume).await && engine.containers(&live.home.store.home.label()).await.unwrap().is_empty());
}
/// Each service runs as its user and writes into its data.
#[tokio::test]
#[ignore = "run with a Docker Engine by hand: it makes containers, networks, volumes and images in it and removes them again"]
async fn owner() {
    Live::run("live-d", |live| async move { owners(&live).await }).await;
}
/// Its name, `USER`, where the data is, and what the image has.
type Case = (&'static str, &'static str, &'static str, &'static [(&'static str, There)]);
async fn owners(live: &Live) {
    use There::{File, Folder, Link};
    let engine = &live.site.engine;
    let cases: [Case; 12] = [
        ("usual", "app", "/data", &[("data", Folder(5, 6)), ("data/file", File("of the image"))]),
        ("declared", "app", "/data", &[("data", Folder(5, 6)), ("data/file", File("of the image"))]),
        ("number", "4444", "/data", &[("data", Folder(0, 0))]),
        ("unknown-number", "5555", "/data", &[]),
        ("both", "4444:78", "/data", &[]),
        ("other-group", "app:other", "/data", &[]),
        ("no-user", "", "/data", &[("data", Folder(5, 6))]),
        ("second-root", "toor", "/data", &[]),
        ("absent", "app", "/srv/new/data", &[]),
        ("linked-parent", "app", "/link/db", &[("srv/db", Folder(0, 0)), ("link", Link("srv"))]),
        ("linked-folder", "app", "/data", &[("srv/db", Folder(0, 0)), ("two", Link("/srv/db")), ("data", Link("two"))]),
        ("linked-to-nothing", "app", "/data", &[("data", Link("/srv/none"))]),
    ];
    let script = "[ \"$(stat -c %u:%g:%a \"$1/\")\" = \"$(id -u):$(id -g):755\" ] && [ ! -e \"$1/file\" ] && echo x >\"$1/written\"";
    for (name, user, mount, files) in &cases {
        let image = live
            .image(
                name,
                user,
                files,
                if *name == "declared" { mount } else { "/cache" },
                &["/bin/sh", "-c", script, "sh", mount],
            )
            .await;
        let links = async |id: &str| {
            let mut links = Vec::new();
            for (path, _) in files.iter().filter(|(_, there)| matches!(there, Link(_))) {
                links.push(engine.link_target(id, &format!("/{path}")).await.unwrap().expect(path));
            }
            links
        };
        let lines = DATA.replace("/data", mount);
        let service = live.service(name);
        let spec = live.register(name, &image, &lines).await;
        // Ended between the creation and the owner, and in the middle of the
        // owner; and then nothing went wrong (15-59).
        for ended in ["created", "half", "whole"] {
            register_volume(engine, service, 1).await.unwrap();
            let container = if ended == "whole" {
                create(&live.site, service, &spec).await.unwrap_or_else(|failure| panic!("{name}: {}", failure.message))
            } else {
                network(&live.site, service).await.unwrap();
                let limits = Limits { memory: 128 << 20, memory_swap: 128 << 20, nano_cpus: Some(1_000_000_000) };
                let object = Object::Service(spec.number.clone());
                let made = engine.create(&service.names().name(&object), body(service, &spec, &limits)).await;
                let (id, _) = made.unwrap();
                if ended == "half" && !user.is_empty() && links(&id).await.is_empty() {
                    let (parent, tar) = data_owner::entry(mount, (0, 0), data_owner::HALF).unwrap();
                    engine.put_archive(&id, &parent, tar, true).await.unwrap();
                }
                let settled = ensure(&live.site, service, &spec).await;
                let settled = settled.unwrap_or_else(|failure| panic!("{name}, {ended}: {}", failure.message));
                assert_eq!(settled.id, id);
                settled
            };
            let volumes = if *name == "declared" { 1 } else { 2 };
            assert_eq!(container.volumes.len(), volumes, "{name}: {:?}", container.volumes);
            let before = links(&container.id).await;
            assert_eq!(live.ends(&container.id).await, 0, "{name}, {ended}");
            // The second run finds what the first has written, and its owner.
            assert_eq!(live.ends(&container.id).await, 0, "{name}, {ended}, again");
            assert_eq!(links(&container.id).await, before, "{name}: a link of the image is another one");
            println!("{name}, {ended}: ok");
            remove_all(engine, service, true, &mut Vec::new()).await.unwrap();
        }
    }

    // Somebody's data, and more of it than is read, stays as it is.
    let (image, service) = (live.image("kept", "app", &[], "/cache", &["/bin/true"]).await, live.service("kept"));
    let spec = live.register("kept", &image, DATA).await;
    register_volume(engine, service, 1).await.unwrap();
    network(&live.site, service).await.unwrap();
    let limits = Limits { memory: 128 << 20, memory_swap: 128 << 20, nano_cpus: None };
    let name = service.names().name(&Object::Service(spec.number.clone()));
    let (id, _) = engine.create(&name, body(service, &spec, &limits)).await.unwrap();
    let mut head = tar::Header::new_gnu();
    head.set_mode(0o600);
    head.set_size(300_000);
    let mut tar = tar::Builder::new(Vec::new());
    tar.append_data(&mut head, "table", &[7; 300_000][..]).unwrap();
    engine.put_archive(&id, "/data", tar.into_inner().unwrap(), false).await.unwrap();
    let all = async || engine.archive(&id, "/data", 1 << 20).await.unwrap();
    let before = all().await;
    assert!(before.len() > 300_000);
    ensure(&live.site, service, &spec).await.unwrap();
    assert!(before == all().await, "the data is not as it was");

    // With `userns-remap` the first is refused, and its owner would shut out
    // the second, although it is root.
    let write = ["/bin/sh", "-c", "echo x >/data/written"];
    let service = live.service("next");
    for user in ["70000", ""] {
        let image = live.image(&format!("next-{user}"), user, &[], "/cache", &write).await;
        let spec = live.register("next", &image, DATA).await;
        register_volume(engine, service, 1).await.unwrap();
        match create(&live.site, service, &spec).await {
            Ok(made) => {
                assert_eq!(live.ends(&made.id).await, 0, "user {user:?}");
                engine.remove(&made.id).await.unwrap();
            }
            Err(failure) => {
                println!("{}", failure.message);
                assert!(user == "70000" && failure.message.contains("cannot be mapped"), "{}", failure.message);
            }
        }
    }

    // Nobody can say whom this is, so it does not become anybody's.
    let image = live.image("nobody", "nobody-here", &[], "/cache", &["/bin/sh"]).await;
    let spec = live.register("nobody", &image, DATA).await;
    let service = live.service("nobody");
    register_volume(engine, service, 1).await.unwrap();
    let failure = create(&live.site, service, &spec).await.unwrap_err();
    println!("{}", failure.message);
    assert!(failure.message.contains("nobody-here"), "{}", failure.message);
    assert!(engine.container(&service.names().name(&Object::Service(spec.number.clone()))).await.unwrap().is_none());
}
