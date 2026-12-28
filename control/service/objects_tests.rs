use super::*;
use crate::service::{
    data_owner::tests::seen,
    fake_engine::{How, Image, Node, When},
    spec,
    store::TestHome,
    wake::{
        self, Context,
        bench::{Bench, until},
    },
};
use bollard::{
    models::NetworkDisconnectRequest,
    query_parameters::{InspectContainerOptions, RemoveContainerOptions, RenameContainerOptions},
};

fn with(label: &str, config: &str, check: impl FnOnce(ContainerCreateBody, Service<'_>)) {
    let home = TestHome::new(label);
    home.add("web", config);
    let service = home.store.service("web").unwrap();
    let spec = service.spec().unwrap().unwrap();
    let limits = Limits { memory: 128 << 20, memory_swap: 128 << 20, nano_cpus: Some(1_000_000_000) };
    check(body(service, &spec, &limits), service);
}

/// The engine may not start it by itself, keep its output, or publish a port.
#[test]
fn a_container_is_started_and_reached_by_hamn_alone() {
    with("o-plain", TestHome::CONFIG, |body, service| {
        let host = body.host_config.unwrap();
        assert_eq!(host.restart_policy.unwrap().name, Some(RestartPolicyNameEnum::NO));
        assert_eq!(host.log_config.unwrap().typ.as_deref(), Some("none"));
        assert!(host.port_bindings.is_none() && host.publish_all_ports.is_none() && host.binds.is_none());
        assert_eq!((host.memory, host.memory_swap), (Some(128 << 20), Some(128 << 20)));
        assert_eq!(host.network_mode, Some(service.names().name(&Object::Network)));
        // Those of the image.
        assert!(body.entrypoint.is_none() && body.cmd.is_none() && body.env.is_none());
        assert!(host.extra_hosts.is_none() && body.networking_config.is_none());
        let labels = body.labels.unwrap().into_iter().collect();
        let name =
            service.names().name(&Object::Service(spec::spec(&service.definition().unwrap().unwrap()).unwrap().number));
        assert!(service.store.home.owned(&name, &labels, false).is_some());
    });
}

#[test]
fn a_target_has_a_name_and_an_address_of_its_own() {
    let config = TestHome::CONFIG.replace("cpus: 1", "cpus: 1\nconnects: [db, cache-1]\ncommand: [run]\nargs: [a, b]");
    with("o-targets", &config, |body, service| {
        let host = body.host_config.unwrap();
        let addresses = link_local(2).unwrap();
        let hosts = [format!("db:{}", addresses.targets[0]), format!("cache-1:{}", addresses.targets[1])];
        assert_eq!(host.extra_hosts.unwrap(), hosts);
        let network = service.names().name(&Object::Network);
        let endpoints = body.networking_config.unwrap().endpoints_config.unwrap();
        let own = endpoints[&network].ipam_config.as_ref().unwrap().link_local_ips.clone().unwrap();
        assert_eq!(own, [addresses.service.to_string()]);
        assert_eq!(
            (body.entrypoint.unwrap(), body.cmd.unwrap()),
            (vec!["run".to_owned()], vec!["a".to_owned(), "b".into()])
        );
    });
}

const DATA: &str = "idleSeconds: 60\ndata: {mountPoint: /data, sizeGiB: 1}";
const PLAIN: &str = "idleSeconds: 60";

/// The service `web`, with its container and nothing running.
struct Web {
    bench: Bench,
    context: Context,
    site: Site,
    spec: Spec,
}
impl Web {
    async fn new(label: &str, lines: &str) -> Self {
        let web = Self::without_container(label, lines).await;
        web.bench.make("web", &web.spec).await;
        web
    }
    /// Its image has a user of its own and declares a volume.
    async fn without_container(label: &str, lines: &str) -> Self {
        let bench = Bench::new(label).await;
        let files = [("/etc/passwd", Node::File("root:x:0:0::/:\napp:x:4444:4445::/:\n".into()))];
        bench.engine.image(
            "app",
            Image {
                user: "app".into(),
                volumes: vec!["/cache".into()],
                files: files.map(|(path, node)| (path.to_owned(), node)).into(),
                ..Image::default()
            },
        );
        bench.register("web", &bench.app, lines).await;
        let context = bench.context("web");
        let site = wake::site(&context).await.unwrap();
        let spec = context.service().spec().unwrap().unwrap();
        Self { bench, context, site, spec }
    }
    fn service(&self) -> Service<'_> {
        self.context.service()
    }
    fn engine(&self) -> &Engine {
        &self.site.engine
    }
    fn holdings(&self) -> store::Holdings {
        self.service().holdings().unwrap().unwrap()
    }
    fn name(&self, object: Object) -> String {
        self.service().names().name(&object)
    }
    fn volume(&self) -> String {
        self.name(Object::Volume)
    }
    async fn ensure(&self) -> Result<Container> {
        ensure(&self.site, self.service(), &self.spec).await
    }
    async fn quiet(&self) -> Answer<Found> {
        let numbers = [self.spec.number.clone()];
        quiet(self.engine(), self.service(), &numbers, Probes::Remove, GRACE, Duration::from_secs(5)).await
    }
    async fn runs(&self, name: &str) -> bool {
        self.engine().container(name).await.unwrap().unwrap().running
    }
    /// As `docker container prune` does it: volumes without a name stay.
    async fn prune(&self, id: &str) {
        self.engine().docker().remove_container(id, None::<RemoveContainerOptions>).await.unwrap();
    }
    /// What the user runs from an image that `docker commit` made of it.
    async fn copy(&self) -> String {
        let object = Object::Service(self.spec.number.clone());
        let limits = Limits { memory: 128 << 20, memory_swap: 128 << 20, nano_cpus: None };
        let mut body = body(self.service(), &self.spec, &limits);
        assert_eq!(body.labels, Some(labels(self.service(), &object)));
        body.host_config.as_mut().unwrap().network_mode = Some("bridge".into());
        body.networking_config = None;
        let (id, _) = self.engine().create("copy", body).await.unwrap();
        self.engine().start(&id).await.unwrap();
        id
    }
    /// Everything exists once, belongs together, is recorded and may be started.
    async fn is_whole(&self, shown: &str) {
        let container = self.engine().container(&self.name(Object::Service(self.spec.number.clone()))).await;
        let container = container.unwrap().unwrap_or_else(|| panic!("{shown}: no container"));
        let (holdings, snapshot) = (self.holdings(), self.bench.engine.snapshot());
        let made = &holdings.containers["7"];
        assert_eq!(made.id, container.id, "{shown}");
        assert!(!container.running && container.limits.memory == 128 << 20, "{shown}");
        assert_eq!(snapshot.networks.into_iter().collect::<Vec<_>>(), [(self.name(Object::Network), holdings.network_id.unwrap())], "{shown}");
        assert_eq!(snapshot.containers.len(), 1, "{shown}: {:?}", snapshot.containers);
        let mut volumes = made.anonymous_volumes.clone();
        assert_eq!(volumes.len(), 1, "{shown}");
        if let Some(mount) = &self.spec.data_mount {
            volumes.push(self.volume());
            let labels = self.engine().volume(&self.volume()).await.unwrap().unwrap();
            assert_eq!(labels[LABEL_VOLUME], holdings.volume.unwrap().value, "{shown}");
            assert_eq!(seen(self.engine(), &container.id, mount).await.0, (4444, 4445), "{shown}");
        }
        volumes.sort();
        assert_eq!(snapshot.volumes.into_keys().collect::<Vec<_>>(), volumes, "{shown}");
    }
}

#[tokio::test]
async fn unrecorded_network_is_adopted() {
    let web = Web::new("ob-net", PLAIN).await;
    let id = web.holdings().network_id.unwrap();
    web.service().update_holdings(|holdings| holdings.network_id = None).unwrap();
    let container = web.ensure().await.unwrap();
    assert_eq!(web.holdings().network_id.as_ref(), Some(&id));
    assert_eq!(web.bench.engine.snapshot().networks.into_values().collect::<Vec<_>>(), [id]);
    assert_eq!(container.id, web.holdings().containers["7"].id);
}

#[tokio::test]
async fn unrecorded_volume_is_adopted() {
    let web = Web::without_container("ob-vol", DATA).await;
    let register = async || register_volume(web.engine(), web.service(), 3).await;
    assert_eq!(register().await.unwrap(), Volume::New);
    let first = web.holdings().volume.unwrap();
    assert!(first.value.len() == 32 && first.size_gib == 3);
    assert_eq!(register().await.unwrap(), Volume::Same);
    let other = store::Volume { value: "another".into(), size_gib: 3 };
    for recorded in [None, Some(other)] {
        let is_another = recorded.is_some();
        web.service().update_holdings(|holdings| holdings.volume = recorded).unwrap();
        assert_eq!(ensure(&web.site, web.service(), &web.spec).await.unwrap_err().code, "conflict");
        if is_another {
            // While the service is registered its data are the recorded ones.
            assert_eq!(register().await.unwrap_err().code, "conflict");
            web.service().set_deleted(true).unwrap();
        }
        assert_eq!(register().await.unwrap(), Volume::Adopted);
        assert_eq!(web.holdings().volume.as_ref(), Some(&first));
        web.service().set_deleted(false).unwrap();
    }

    // The name alone, and the labels of another home.
    web.engine().remove_volume(&web.volume()).await.unwrap();
    web.service().update_holdings(|holdings| holdings.volume = None).unwrap();
    let mut theirs = labels(web.service(), &Object::Volume);
    theirs.insert(LABEL_VOLUME.into(), first.value.clone());
    theirs.insert("dev.hamn.home".into(), "0123456789abcdef".into());
    for (labels, is_dockers) in [(HashMap::new(), true), (theirs, false)] {
        web.engine().create_volume(&web.volume(), labels).await.unwrap();
        let failure = register().await.unwrap_err();
        assert_eq!(failure.code, "conflict");
        assert!(failure.message.contains(&web.volume()) && failure.message.contains("unix:///no/such/docker.sock"));
        let command = format!("docker volume rm {}", web.volume());
        assert_eq!(failure.message.contains(&command), is_dockers, "{}", failure.message);
        assert!(web.holdings().volume.is_none());
        web.engine().remove_volume(&web.volume()).await.unwrap();
    }
}

#[tokio::test]
async fn missing_volume_fails() {
    let web = Web::new("ob-gone", DATA).await;
    let first = web.holdings();
    let is_told = |failure: Failure| {
        assert_eq!(failure.code, "operationFailed");
        for part in [web.volume().as_str(), "unix:///no/such/docker.sock", "vm delete"] {
            assert!(failure.message.contains(part), "{}", failure.message);
        }
    };
    web.engine().remove(&first.containers["7"].id).await.unwrap();
    web.engine().remove_volume(&web.volume()).await.unwrap();
    is_told(web.ensure().await.unwrap_err());
    is_told(create(&web.site, web.service(), &web.spec).await.unwrap_err());
    is_told(register_volume(web.engine(), web.service(), 1).await.unwrap_err());
    // Nothing was made in its place, and nothing is called lost.
    let left = web.bench.engine.snapshot();
    assert!(left.containers.is_empty() && left.volumes.is_empty());
    assert_eq!(serde_json::to_value(web.holdings()).unwrap(), serde_json::to_value(&first).unwrap());

    web.service().set_deleted(true).unwrap();
    assert_eq!(register_volume(web.engine(), web.service(), 1).await.unwrap(), Volume::New);
    assert_ne!(web.holdings().volume, first.volume);
}

/// The engine makes a missing volume with the container, empty and without
/// labels: a service would lose its data without a word.
#[tokio::test]
async fn a_volume_that_goes_while_the_container_is_made_is_missed() {
    let web = Web::without_container("ob-race", DATA).await;
    register_volume(web.engine(), web.service(), 1).await.unwrap();
    let asks = format!("POST /containers/create?name={}", web.name(Object::Service(web.spec.number.clone())));
    web.bench.engine.fail(&asks, 1, When::Before, How::Hold);
    let prune = async {
        until("the container is asked for", async || {
            web.bench.engine.requests().iter().any(|request| request.starts_with(&asks))
        })
        .await;
        web.engine().remove_volume(&web.volume()).await.unwrap();
        web.bench.engine.release();
    };
    let (made, ()) = tokio::join!(create(&web.site, web.service(), &web.spec), prune);
    let failure = made.unwrap_err();
    assert_eq!(failure.code, "conflict", "{}", failure.message);
    assert!(failure.message.contains(&format!("docker volume rm {}", web.volume())), "{}", failure.message);
    let left = web.bench.engine.snapshot();
    assert!(left.containers.is_empty() && web.holdings().containers.is_empty());
    assert_eq!(left.volumes.into_keys().collect::<Vec<_>>(), [web.volume()]);
}

#[tokio::test]
async fn lost_container_is_said() {
    let web = Web::new("ob-lost", DATA).await;
    let first = web.ensure().await.unwrap();
    assert!(web.holdings().root_disk_lost_ms.is_none());
    assert_eq!(web.ensure().await.unwrap().id, first.id);
    web.prune(&first.id).await;
    let second = web.ensure().await.unwrap();
    assert_ne!(second.id, first.id);
    let holdings = web.holdings();
    assert!(holdings.root_disk_lost_ms.is_some());
    assert_eq!(holdings.containers["7"].id, second.id);
    web.is_whole("again").await;
}

/// Written before it is made again, or a crash between the two would hide it.
#[tokio::test]
async fn a_loss_is_recorded_before_it_is_repaired() {
    let web = Web::new("ob-order", PLAIN).await;
    web.prune(&web.holdings().containers["7"].id).await;
    web.bench.engine.fail("POST /containers/create", 1, When::Before, How::Status(500, "no"));
    web.ensure().await.unwrap_err();
    assert!(web.holdings().root_disk_lost_ms.is_some());
}

#[tokio::test]
async fn container_needs_no_image() {
    let web = Web::new("ob-image", PLAIN).await;
    web.bench.engine.fail("GET /images", 1, When::Before, How::Status(404, "No such image"));
    web.ensure().await.unwrap();
}

#[tokio::test]
async fn lost_container_without_image_fails() {
    let web = Web::new("ob-both", PLAIN).await;
    let first = web.holdings();
    web.engine().remove(&first.containers["7"].id).await.unwrap();
    for tag in ["app:latest", &web.service().names().image_tag(&web.spec.image_id).unwrap()] {
        web.engine().untag(tag).await.unwrap();
    }
    let failure = web.ensure().await.unwrap_err();
    assert_eq!(failure.code, "operationFailed");
    assert!(failure.message.contains("vm apply"), "{}", failure.message);
    assert!(web.holdings().root_disk_lost_ms.is_none());
}

#[tokio::test]
async fn network_is_made_again() {
    let web = Web::new("ob-prune", PLAIN).await;
    let (id, old) = (web.holdings().containers["7"].id.clone(), web.holdings().network_id.unwrap());
    // Once after it has run, when the container has the ID of its network.
    web.engine().start(&id).await.unwrap();
    web.quiet().await.unwrap();
    web.engine().remove_network(&old).await.unwrap();
    let container = web.ensure().await.unwrap();
    let new = web.holdings().network_id.unwrap();
    assert_ne!(new, old);
    assert_eq!(container.id, id);
    assert!(web.holdings().root_disk_lost_ms.is_none());
    web.engine().start(&id).await.unwrap();
    let running = web.engine().container(&id).await.unwrap().unwrap();
    assert_eq!(running.networks[&web.name(Object::Network)].0, new);
}

/// One without an entry would start, without any network and without an error.
#[tokio::test]
async fn connects_before_start() {
    let bench = Bench::new("o-entry").await;
    bench.add("db", &bench.app, PLAIN).await;
    bench.add("web", &bench.app, "idleSeconds: 60\nconnects: [db]").await;
    let context = bench.context("web");
    let (service, site) = (context.service(), wake::site(&context).await.unwrap());
    let spec = service.spec().unwrap().unwrap();
    let network = service.names().name(&Object::Network);
    let id = service.holdings().unwrap().unwrap().containers["7"].id.clone();
    let leave = async || {
        let body = NetworkDisconnectRequest { container: id.clone(), force: Some(true) };
        site.engine.docker().disconnect_network(&network, body).await.unwrap();
        assert!(site.engine.container(&id).await.unwrap().unwrap().networks.is_empty());
    };
    leave().await;
    let container = ensure(&site, service, &spec).await.unwrap();
    assert_eq!(container.networks[&network].1, [link_local(1).unwrap().service]);

    leave().await;
    bench.engine.fail(&format!("POST /networks/{}/connect", service.holdings().unwrap().unwrap().network_id.unwrap()), 1, When::Before, How::Answer(Vec::new()));
    let failure = ensure(&site, service, &spec).await.unwrap_err();
    assert!(failure.message.contains("no connection to its network"), "{}", failure.message);
}

/// The LAN of the computer, a VPN: the engine would take them all the same.
#[tokio::test]
async fn skips_routes() {
    let web = Web::without_container("ob-lan", PLAIN).await;
    // Everything that is private but this.
    let free = Ipv4Addr::new(192, 168, 7, 16);
    let mut routes = vec!["10.0.0.0/8".to_owned(), "172.16.0.0/12".into()];
    for prefix in 17..=28 {
        let beside = (u32::from(free) >> (32 - prefix) ^ 1) << (32 - prefix);
        routes.push(format!("{}/{prefix}", Ipv4Addr::from(beside)));
    }
    let say = |routes: &[String]| {
        let lines: String = routes.iter().map(|route| format!("route {route}\n")).collect();
        web.bench.engine.says("routes", &format!("{lines}end\n"), Some(0));
    };
    say(&routes);
    create(&web.site, web.service(), &web.spec).await.unwrap();
    let made = web.engine().network(&web.holdings().network_id.unwrap()).await.unwrap().unwrap();
    assert_eq!(made.subnets, [format!("{free}/28")]);

    web.engine().remove(&web.holdings().containers["7"].id).await.unwrap();
    web.engine().remove_network(&made.id).await.unwrap();
    routes.push(format!("{free}/28"));
    say(&routes);
    let failure = web.ensure().await.unwrap_err();
    assert!(failure.message.contains("in use"), "{}", failure.message);
    assert!(web.bench.engine.snapshot().networks.is_empty());
}

#[tokio::test]
async fn no_routes_no_network() {
    let web = Web::without_container("ob-blind", PLAIN).await;
    for (said, status) in [("", 1), ("route 10.0.0.0/8\n", 0), ("route 10.0.0.0/8\nend\n", 1)] {
        web.bench.engine.says("routes", said, Some(status));
        create(&web.site, web.service(), &web.spec).await.unwrap_err();
        let left = web.bench.engine.snapshot();
        assert!(left.networks.is_empty() && left.containers.is_empty(), "{left:?}");
    }
}

#[tokio::test]
async fn cpus_are_lowered() {
    let web = Web::without_container("ob-cpus", DATA).await;
    let mut spec = web.spec.clone();
    spec.wanted.cpus = 8;
    register_volume(web.engine(), web.service(), 1).await.unwrap();
    let made = create(&web.site, web.service(), &spec).await.unwrap();
    assert_eq!(made.limits.nano_cpus, 2_000_000_000);
    let told = [("rootGiB", None), ("data.sizeGiB", None), ("cpus", Some("2"))];
    let told = told.map(|(key, instead): (_, Option<&str>)| (key.to_owned(), instead.map(str::to_owned)));
    assert_eq!(web.holdings().not_applied, told);
    // And at a wake of one that has other limits.
    let limits = Limits { memory: 64 << 20, memory_swap: 64 << 20, nano_cpus: Some(1_000_000_000) };
    web.engine().update(&made.id, &limits).await.unwrap();
    let again = ensure(&web.site, web.service(), &spec).await.unwrap();
    assert_eq!((again.id, again.limits.nano_cpus, again.limits.memory), (made.id, 2_000_000_000, 128 << 20));
}

#[tokio::test]
async fn anonymous_volumes() {
    let web = Web::new("ob-nameless", DATA).await;
    let nameless = |web: &Web| {
        let mut volumes = web.bench.engine.snapshot().volumes;
        volumes.remove(&web.volume()).expect("the data");
        volumes.into_keys().collect::<Vec<_>>()
    };
    let first = web.holdings().containers["7"].clone();
    assert_eq!(nameless(&web), first.anonymous_volumes);
    // `docker container prune` leaves it, and the next wake knows its name.
    web.prune(&first.id).await;
    assert_eq!(nameless(&web), first.anonymous_volumes);
    web.ensure().await.unwrap();
    assert_eq!(nameless(&web), web.holdings().containers["7"].anonymous_volumes);
    assert_ne!(nameless(&web), first.anonymous_volumes);
    remove_all(web.engine(), web.service(), false, &mut Vec::new()).await.unwrap();
    assert_eq!(nameless(&web), Vec::<String>::new());
    assert!(web.holdings().volume.is_some() && web.holdings().containers.is_empty());
    remove_all(web.engine(), web.service(), true, &mut Vec::new()).await.unwrap();
    assert!(web.bench.engine.snapshot().volumes.is_empty() && web.holdings().volume.is_none());
}

/// The record is a file, and only the engine's own names are of volumes without one.
#[tokio::test]
async fn a_recorded_name_is_no_reason_to_remove_a_volume_that_has_one() {
    let web = Web::new("ob-named", DATA).await;
    web.engine().create_volume("theirs", HashMap::new()).await.unwrap();
    let names = [web.volume(), "theirs".into()];
    web.service()
        .update_holdings(|holdings| holdings.containers.get_mut("7").unwrap().anonymous_volumes.extend(names))
        .unwrap();
    remove_all(web.engine(), web.service(), false, &mut Vec::new()).await.unwrap();
    let volumes: Vec<_> = web.bench.engine.snapshot().volumes.into_keys().collect();
    assert_eq!(volumes, [web.volume(), "theirs".into()]);
}

/// The engine gives the ID of a container of the user for the one that it made, and
/// in the second case does not tell what that is.
#[tokio::test]
async fn another_container_is_not_taken_for_the_one_that_was_made() {
    for (label, is_told, code) in [("ob-other-id", true, "invalidResponse"), ("ob-other-id-2", false, "operationFailed")] {
        another_container_is_given(label, is_told, code).await;
    }
}
async fn another_container_is_given(label: &str, is_told: bool, code: &str) {
    let web = Web::without_container(label, DATA).await;
    register_volume(web.engine(), web.service(), 1).await.unwrap();
    let body = ContainerCreateBody { image: Some(web.bench.app.clone()), ..ContainerCreateBody::default() };
    let (theirs, _) = web.engine().create("theirs", body).await.unwrap();
    let answer = serde_json::json!({"Id": theirs, "Warnings": []}).to_string();
    web.bench.engine.fail("POST /containers/create?name=hamn", 1, When::Before, How::Answer(answer.into()));
    if !is_told {
        web.bench.engine.fail(&format!("GET /containers/{theirs}"), 1, When::Before, How::Status(500, "no"));
    }
    let failure = make(&web.site, web.service(), &web.spec).await.err().unwrap();
    assert_eq!(failure.code, code, "{}", failure.message);
    assert!(web.engine().container(&theirs).await.unwrap().is_some(), "it was removed");
    assert!(web.holdings().containers.is_empty());
}

/// It has the name of the service, and what it is cannot be told: nobody can say
/// that nothing runs.
#[tokio::test]
async fn a_container_that_cannot_be_told_is_no_stopped_service() {
    let web = Web::new("ob-unlabelled", PLAIN).await;
    let id = web.ensure().await.unwrap().id;
    web.engine().start(&id).await.unwrap();
    let mut said = web.engine().docker().inspect_container(&id, None::<InspectContainerOptions>).await.unwrap();
    said.config.as_mut().unwrap().labels = None;
    let answer = serde_json::to_vec(&said).unwrap();
    web.bench.engine.fail(&format!("GET /containers/{id}/json"), 1, When::Before, How::Answer(answer));
    assert!(matches!(web.quiet().await, Err(Fault::Broken(_))));
}

/// Requirement 12.17: a tag that looks like one of Hamn's, and one of Hamn's that
/// the user gave to another image.
#[tokio::test]
async fn a_tag_that_is_not_on_its_image_stays() {
    let web = Web::new("ob-tag", PLAIN).await;
    let service = web.service();
    let names = service.names();
    let id = web.bench.engine.image("theirs", Image::default());
    let tags = [format!("{}:release-test-web", names.image_repository()), names.image_tag(&web.bench.app).unwrap()];
    for tag in &tags {
        web.engine().tag(&id, tag).await.unwrap();
    }
    let mut left = Vec::new();
    remove_all(web.engine(), web.service(), false, &mut left).await.unwrap();
    let there = web.bench.engine.snapshot().tags;
    assert!(tags.iter().all(|tag| there.contains(tag)), "{there:?}");
    assert!(left.len() == 2 && left.iter().all(|left| left.contains("Hamn did not give it")), "{left:?}");
}

/// Between the empty image of Hamn and its removal the tag is given to an image of
/// the user, which has no other name.
#[tokio::test]
async fn a_tag_that_moves_on_takes_no_image_with_it() {
    let web = Web::new("ob-moves", PLAIN).await;
    let theirs = web.bench.engine.image("theirs", Image { user: "7".into(), ..Image::default() });
    let tag = web.service().names().image_tag(&web.bench.app).unwrap();
    web.engine().tag(&web.bench.app, &tag).await.unwrap();
    web.bench.engine.fail("POST /images/create?fromSrc", 1, When::After, How::Hold);
    let (left, ()) = tokio::join!(web.engine().drop_tag(&tag, |_| false), async {
        until("the empty image", async || !web.engine().labelled_images().await.unwrap().is_empty()).await;
        web.engine().tag(&theirs, &tag).await.unwrap();
        web.engine().untag("theirs:latest").await.unwrap();
        web.bench.engine.release();
    });
    assert_eq!(left.unwrap(), None);
    assert_eq!(web.engine().image(&tag).await.unwrap().map(|image| image.id), Some(theirs));
    assert_eq!(web.engine().labelled_images().await.unwrap(), [], "the empty image stays without a name");
}

#[tokio::test]
async fn copy_is_left_alone() {
    let web = Web::new("ob-copy", PLAIN).await;
    let copy = web.copy().await;
    let ours = web.ensure().await.unwrap();
    assert_ne!(ours.id, copy);
    web.engine().start(&ours.id).await.unwrap();
    assert!(web.quiet().await.unwrap().service_ran);
    assert!(!web.runs(&ours.id).await && web.runs(&copy).await);
    // Also when nothing says any more which one is ours.
    web.engine().remove(&ours.id).await.unwrap();
    web.service().update_holdings(|holdings| holdings.containers.clear()).unwrap();
    assert_ne!(web.ensure().await.unwrap().id, copy);
    remove_all(web.engine(), web.service(), true, &mut Vec::new()).await.unwrap();
    assert!(web.runs(&copy).await);
}

#[tokio::test]
async fn second_writer_is_refused() {
    let web = Web::new("ob-writer", DATA).await;
    let copy = web.copy().await;
    let failure = web.ensure().await.unwrap_err();
    assert_eq!(failure.code, "conflict");
    assert!(failure.message.contains("container copy") && failure.message.contains(&web.volume()), "{}", failure.message);
    // It keeps `vm stop` from nothing.
    web.quiet().await.unwrap();
    assert!(web.runs(&copy).await);
    web.engine().stop(&copy, GRACE).await.unwrap();
    web.ensure().await.unwrap();
}

#[tokio::test]
async fn renamed_is_found() {
    let web = Web::new("ob-renamed", PLAIN).await;
    let id = web.holdings().containers["7"].id.clone();
    let options = RenameContainerOptions { name: "mine".into() };
    web.engine().docker().rename_container(&id, options).await.unwrap();
    let container = web.ensure().await.unwrap();
    assert_eq!((container.id.as_str(), container.name.as_str()), (id.as_str(), "mine"));
    web.engine().start(&id).await.unwrap();
    web.quiet().await.unwrap();
    assert!(!web.runs("mine").await);
    remove_all(web.engine(), web.service(), false, &mut Vec::new()).await.unwrap();
    assert!(web.bench.engine.snapshot().containers.is_empty());
}

#[tokio::test]
async fn other_home_is_not_touched() {
    let web = Web::new("ob-home", DATA).await;
    let ours = web.ensure().await.unwrap();
    web.engine().start(&ours.id).await.unwrap();
    let before = web.bench.engine.snapshot();

    let home = TestHome::new("ob-home-2");
    home.add("web", &web.service().config().unwrap().unwrap());
    let context = Context { store: home.store.clone(), ..web.context.clone() };
    let service = context.service();
    let id = web.holdings().engine_id;
    service.update_holdings(|holdings| holdings.engine_id = id).unwrap();
    register_volume(web.engine(), service, 1).await.unwrap();
    let theirs = create(&web.site, service, &web.spec).await.unwrap();
    assert_ne!(theirs.id, ours.id);
    let within = Duration::from_secs(5);
    let found = quiet(web.engine(), service, std::slice::from_ref(&web.spec.number), Probes::Remove, GRACE, within);
    assert!(!found.await.unwrap().service_ran);
    // One that this home recorded by mistake is still not its own.
    service.update_holdings(|holdings| holdings.containers.get_mut("7").unwrap().id = ours.id.clone()).unwrap();
    remove_all(web.engine(), service, true, &mut Vec::new()).await.unwrap();
    assert!(web.runs(&ours.id).await);
    assert_eq!(web.bench.engine.snapshot(), before);
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Flow {
    Registration,
    LostContainer,
    LostNetwork,
}
impl Flow {
    async fn begin(self, label: &str) -> Web {
        if self == Flow::Registration {
            return Web::without_container(label, DATA).await;
        }
        let web = Web::new(label, DATA).await;
        let holdings = web.holdings();
        if self == Flow::LostContainer {
            web.prune(&holdings.containers["7"].id).await;
        } else {
            web.engine().remove_network(&holdings.network_id.unwrap()).await.unwrap();
        }
        web
    }
    async fn go(self, web: &Web) -> Result<()> {
        if self == Flow::Registration {
            register_volume(web.engine(), web.service(), 1).await?;
        }
        web.ensure().await.map(drop)
    }
    /// How many requests it sends when nothing fails.
    async fn requests(self) -> usize {
        let web = self.begin(&format!("ob-{}", self as u8)).await;
        let before = web.bench.engine.requests().len();
        self.go(&web).await.unwrap();
        web.is_whole("no failure").await;
        web.bench.engine.requests().len() - before
    }
    async fn fails(self, nth: usize, way: usize) {
        let (when, how) = WAYS[way].clone();
        let shown = format!("{self:?}, request {nth}, {when:?} {how:?}");
        let web = self.begin(&format!("ob-{}-{nth}-{way}", self as u8)).await;
        let asked = web.bench.engine.requests().len() + nth;
        web.bench.engine.fail("", nth, when, how.clone());
        let killed = until(&shown, async || matches!(how, How::Hold) && web.bench.engine.requests().len() >= asked);
        tokio::select! {
            done = self.go(&web) => drop(done),
            _ = async { killed.await; tokio::time::sleep(Duration::from_millis(20)).await } => {}
        }
        web.bench.engine.mend();
        // What a wake does before `ensure`.
        web.quiet().await.unwrap_or_else(|fault| panic!("{shown}: {fault:?}"));
        self.go(&web).await.unwrap_or_else(|failure| panic!("{shown}: {failure:?}"));
        web.is_whole(&shown).await;
    }
}
const WAYS: [(When, How); 4] = [
    (When::Before, How::Drop),
    (When::After, How::Drop),
    (When::Before, How::Status(500, "no")),
    // The command is killed there.
    (When::After, How::Hold),
];

/// Every request fails in turn, before or after its effect, or its command is
/// killed there. The same command again, or the next wake, puts it right:
/// nothing is there twice, nothing is started without its owner or its data.
#[test]
fn every_request_may_fail() {
    let run = || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let mut cases = Vec::new();
    for flow in [Flow::Registration, Flow::LostContainer, Flow::LostNetwork] {
        let requests = run().block_on(flow.requests());
        assert!(requests > 8, "{flow:?}: {requests}");
        cases.extend((1..=requests).flat_map(|nth| (0..WAYS.len()).map(move |way| (flow, nth, way))));
    }
    // The records are synchronous files, for which one thread would wait.
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                run().block_on(async {
                    while let Some((flow, nth, way)) = cases.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                        flow.fails(*nth, *way).await;
                    }
                })
            });
        }
    });
}

/// A replacement makes its container while the old version runs with the same
/// data, which can give the empty folder to somebody at any moment. So the owner
/// waits for the first `ensure` of the new version, when nothing runs.
#[tokio::test]
async fn a_running_version_keeps_the_owner_of_its_data() {
    let web = Web::new("o-owner", DATA).await;
    let old = web.holdings().containers["7"].id.clone();
    let owner = async || seen(web.engine(), &old, "/data").await.0;
    let give = async |owner| {
        let (parent, tar) = data_owner::entry("/data", owner, 1000).unwrap();
        web.engine().put_archive(&old, &parent, tar, false).await.unwrap();
    };
    for (number, by_the_old_one, expected) in [("8", None, (4444, 4445)), ("9", Some((70, 71)), (70, 71))] {
        give((0, 0)).await;
        let next = Spec { number: Number::new(number).unwrap(), ..web.spec.clone() };
        let made = create(&web.site, web.service(), &next).await.unwrap();
        assert_eq!(owner().await, (0, 0), "version {number} changed it beside the old one");
        if let Some(changed) = by_the_old_one {
            give(changed).await;
        }
        let ready = ensure(&web.site, web.service(), &next).await.unwrap();
        assert_eq!((ready.id == made.id, owner().await), (true, expected), "version {number}");
        assert_eq!(web.holdings().containers[number].id, ready.id);
    }
}

/// The name decides nothing: it has no label of Hamn.
#[tokio::test]
async fn a_container_of_somebody_else_is_not_touched() {
    let bench = Bench::new("o-foreign").await;
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    let context = bench.context("web");
    let (service, site) = (context.service(), wake::site(&context).await.unwrap());
    let spec = service.spec().unwrap().unwrap();
    let ours = ensure(&site, service, &spec).await.unwrap();
    site.engine.remove(&ours.id).await.unwrap();
    let body = ContainerCreateBody { image: Some(bench.app.clone()), ..ContainerCreateBody::default() };
    let (theirs, _) = site.engine.create(bare(&ours.name), body).await.unwrap();
    site.engine.start(&theirs).await.unwrap();
    assert_eq!(ensure(&site, service, &spec).await.err().unwrap().code, "invalidResponse");
    let within = Duration::from_secs(5);
    let quiet = quiet(&site.engine, service, &[spec.number], Probes::Remove, GRACE, within).await;
    assert!(matches!(quiet, Err(Fault::Broken(_))));
    remove_all(&site.engine, service, true, &mut Vec::new()).await.unwrap();
    assert!(site.engine.container(&theirs).await.unwrap().unwrap().running);
}
