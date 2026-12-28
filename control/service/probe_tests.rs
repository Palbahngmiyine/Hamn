//! What a helper says, from the fake engine and, by hand, from a real one.
use super::*;
use crate::service::{
    engine::Reach,
    fake_engine::{FakeEngine, How, When},
    store::{Place, TestHome},
    wake::{self, bench},
};
use futures_util::StreamExt;
use std::sync::Arc;

const BOOT: &str = "01234567-89ab-cdef-0123-456789abcdef";

#[test]
fn a_machine_is_two_whole_lines() {
    let read = |text: &str| machine_in(text.as_bytes()).map(|machine| (machine.boot_id, machine.available_bytes));
    let good = format!("boot_id {BOOT}\nmem_available_kib 7654321\n");
    assert_eq!(read(&good), Some((BOOT.into(), 7_654_321 * 1024)));
    let most = u64::MAX / 1024;
    assert_eq!(read(&good.replace("7654321", &most.to_string())), Some((BOOT.into(), most * 1024)));
    for end in 0..good.len() {
        assert_eq!(read(&good[..end]), None, "cut at {end}");
    }
    for (from, to) in [
        ("7654321", ""),
        ("7654321", "-1"),
        ("7654321", "+1"),
        ("7654321", "1 "),
        ("7654321", "18014398509481984"),
        ("7654321", "99999999999999999999"),
        ("-89ab", "-89AB"),
        ("-89ab", "-89ag"),
        ("-89ab", "89ab-"),
        ("-89ab", ""),
        ("boot_id", "Boot_id"),
        ("\nmem", "\r\nmem"),
        ("\nmem", "\n\nmem"),
    ] {
        assert_eq!(read(&good.replacen(from, to, 1)), None, "{from:?} as {to:?}");
    }
    assert_eq!(read(&format!("{good}\n")), None);
    assert_eq!(read(&format!("{good}{good}")), None);
    assert_eq!(read(&format!("mem_available_kib 1\nboot_id {BOOT}\n")), None);
    assert!(machine_in(&[good.as_bytes(), &[0xff]].concat()).is_none());
}

#[test]
fn routes_are_whole_with_their_end() {
    let read = |text: &str| routes_in(text.as_bytes());
    let of = |routes: &[&str]| Some(routes.iter().map(|route| Subnet::parse(route).unwrap()).collect::<Vec<_>>());
    let good = "route 0.0.0.0/0\nroute 192.168.64.0/24\nroute 192.168.64.9/32\nend\n";
    assert_eq!(read(good), of(&["0.0.0.0/0", "192.168.64.0/24", "192.168.64.9/32"]));
    assert_eq!(read("route 10.0.0.0/8\nend\n"), of(&["10.0.0.0/8"]));
    for end in 0..good.len() {
        assert_eq!(read(&good[..end]), None, "cut at {end}");
    }
    for bad in [
        "end\n",
        "\nend\n",
        "route 10.0.0.0/8\nend\nend\n",
        "route 10.0.0.0/8\nend\nroute 10.0.0.0/8\n",
        "route 10.0.0.0/8\n\nend\n",
        "route 10.0.0.0/8\r\nend\n",
        "route 10.0.0.0\nend\n",
        "route 10.0.0.0/33\nend\n",
        "route ::/0\nend\n",
        "10.0.0.0/8\nend\n",
        "route  10.0.0.0/8\nend\n",
    ] {
        assert_eq!(read(bad), None, "{bad:?}");
    }
    assert!(routes_in(b"route 10.0.0.0/8\n\xff\nend\n").is_none());
}

struct Bench {
    fake: FakeEngine,
    engine: Engine,
    helper: String,
    home: TestHome,
}
impl Bench {
    async fn new(label: &str) -> Self {
        let (fake, home) = (FakeEngine::start().await, TestHome::new(&format!("p-{label}")));
        home.add("web", TestHome::CONFIG);
        // The fake one takes the place of each.
        let engine = fake.engines().engine(&Place::Unix("/no/such/docker.sock".into())).unwrap();
        Self { helper: fake.helper(), fake, engine, home }
    }
    fn service(&self) -> Service<'_> {
        self.home.store.service("web").unwrap()
    }
    async fn site(&self) -> Site {
        let described = self.engine.describe().await.unwrap();
        Site { engine: self.engine.clone(), described, helper: self.helper.clone(), kernel: self.kernel().await }
    }
    fn name(&self) -> String {
        self.service().names().name(&Object::ProbeReader)
    }
    async fn machine(&self) -> Result<Machine> {
        machine(&self.engine, self.service(), &self.helper).await
    }
    async fn routes(&self) -> Result<Vec<Subnet>> {
        routes(&self.engine, self.service(), &self.helper).await
    }
    async fn kernel(&self) -> Kernel {
        kernel(&self.engine, self.service(), &self.helper).await.unwrap()
    }
    fn shared(&self) -> Option<String> {
        self.service().holdings().unwrap().unwrap().shared_kernel
    }
    fn is_empty(&self) -> bool {
        self.fake.snapshot().containers.is_empty()
    }
    /// A container with the name of the helper and these labels.
    async fn taken(&self, labels: HashMap<String, String>) -> String {
        let body = ContainerCreateBody { labels: Some(labels), ..self.reader("machine").body };
        self.engine.create(&self.name(), body).await.unwrap().0
    }
    fn reader(&self, role: &str) -> Helper {
        Helper::new(self.service(), &self.helper, &Object::ProbeReader, "none").command(vec![role.into()])
    }
    /// The network of the service.
    async fn network(&self) -> Network {
        let name = self.service().names().name(&Object::Network);
        if let Some(network) = self.engine.network(&name).await.unwrap() {
            return network;
        }
        let request = bollard::models::NetworkCreateRequest { name: name.clone(), ..Default::default() };
        self.engine.create_network(request).await.unwrap();
        self.engine.network(&name).await.unwrap().unwrap()
    }
    async fn isolation(&self) -> Result<()> {
        isolation(&self.engine, self.service(), &self.helper, &self.network().await).await
    }
    async fn refused(&self) -> Failure {
        let failure = self.isolation().await.expect_err("the engine was not seen to keep networks apart");
        assert!(self.is_empty(), "{failure:?}");
        failure
    }
}

#[test]
fn the_helper_may_only_read() {
    let home = TestHome::new("p-body");
    let service = home.store.service("web").unwrap();
    let body = Helper::new(service, "sha256:1", &Object::ProbeReader, "host").command(vec!["routes".into()]).body;
    let host = body.host_config.unwrap();
    assert_eq!((body.image.as_deref(), body.cmd.unwrap()), (Some("sha256:1"), vec!["routes".to_owned()]));
    assert_eq!(
        (host.network_mode.as_deref(), host.readonly_rootfs, host.pids_limit),
        (Some("host"), Some(true), Some(16))
    );
    // An engine that maps the users of its containers refuses its network else.
    assert_eq!(host.userns_mode.as_deref(), Some("host"));
    assert_eq!((host.cap_drop.unwrap(), host.cap_add), (vec!["ALL".to_owned()], None));
    assert_eq!(host.security_opt.unwrap(), ["no-new-privileges"]);
    assert_eq!((host.privileged, host.binds, host.mounts, body.user), (None, None, None, None));
    let labels = service.names().labels(&Object::ProbeReader);
    assert!(labels.iter().all(|(name, value)| body.labels.as_ref().unwrap()[*name] == *value));
}

#[tokio::test]
async fn a_machine_and_its_routes_are_read() {
    let bench = Bench::new("read").await;
    let machine = bench.machine().await.unwrap();
    assert_eq!((machine.boot_id.len(), machine.available_bytes), (36, 8 << 30));
    let routes = bench.routes().await.unwrap();
    for there in ["0.0.0.0/0", "127.0.0.0/8", "172.17.0.0/16", "192.168.64.9/32"] {
        assert!(routes.contains(&Subnet::parse(there).unwrap()), "{there}");
    }
    assert!(bench.is_empty());
}

#[tokio::test]
async fn an_answer_that_is_not_whole_is_none() {
    let bench = Bench::new("part").await;
    let whole = "route 10.0.0.0/8\nend\n";
    bench.fake.says("routes", whole, Some(0));
    assert_eq!(bench.routes().await.unwrap(), [Subnet::parse("10.0.0.0/8").unwrap()]);
    let endless = "route 10.0.0.0/8\n".repeat(ANSWER_MAX / 10);
    for (said, status, code) in [
        ("route 10.0.0.0/8\n", 0, "invalidResponse"),
        ("", 0, "invalidResponse"),
        (whole, 1, "operationFailed"),
        ("", 1, "operationFailed"),
        (&endless, 0, "invalidResponse"),
    ] {
        bench.fake.says("routes", said, Some(status));
        let failure = bench.routes().await.unwrap_err();
        assert_eq!(failure.code, code, "{} bytes, {status}: {}", said.len(), failure.message);
        assert!(bench.is_empty(), "{failure:?}");
    }
}

#[tokio::test]
async fn a_helper_that_says_nothing_is_given_up() {
    let bench = Bench::new("silent").await;
    bench.fake.says("machine", "boot_id ", None);
    let ask = ("machine", "none");
    let read = read(&bench.engine, bench.service(), &bench.helper, ask, Duration::from_millis(500), machine_in).await;
    assert_eq!(read.err().unwrap().code, "operationFailed");
    assert!(bench.is_empty());
}

#[tokio::test]
async fn a_creation_is_waited_for() {
    let bench = Bench::new("slow").await;
    let within = Duration::from_secs(1);
    bench.fake.fail("POST /containers/create", 1, When::Before, How::Hold);
    let ask = ("machine", "none");
    let read = read(&bench.engine, bench.service(), &bench.helper, ask, within, machine_in);
    let release = async {
        tokio::time::sleep(within * 2).await;
        bench.fake.release();
    };
    let (machine, ()) = tokio::join!(read, release);
    machine.unwrap();
    assert!(bench.is_empty());
}

#[tokio::test]
async fn a_name_that_is_taken_is_freed_only_when_it_is_ours() {
    let bench = Bench::new("taken").await;
    let ours = bench.reader("routes").body.labels.unwrap();
    let left = bench.taken(ours.clone()).await;
    bench.engine.start(&left).await.unwrap();
    bench.routes().await.unwrap();
    assert!(bench.is_empty());

    let foreign = ours.into_iter().skip(1).collect();
    let there = bench.taken(foreign).await;
    let failure = bench.routes().await.unwrap_err();
    assert_eq!(failure.code, "invalidResponse");
    assert!(failure.message.contains(&bench.name()), "{}", failure.message);
    assert_eq!(bench.engine.container(&bench.name()).await.unwrap().unwrap().id, there);
}

#[tokio::test]
async fn a_shared_kernel_is_asked_once_for_each_boot() {
    let bench = Bench::new("kernel").await;
    let boot = clock::boot().unwrap();
    // Another computer: what was believed before goes.
    bench.service().update_holdings(|holdings| holdings.shared_kernel = Some("an earlier boot".into())).unwrap();
    let kernel = bench.kernel().await;
    assert!(!kernel.here && kernel.boot_id != boot);
    assert_eq!(bench.shared(), None);
    if !cfg!(target_os = "linux") {
        // No engine runs on another kernel, so its boot is no boot_id.
        return;
    }
    let asked = |bench: &Bench| bench.fake.requests().len();
    let before = asked(&bench);
    bench.kernel().await;
    assert!(asked(&bench) > before, "another computer can start again at any time");

    bench.fake.says("machine", &format!("boot_id {boot}\nmem_available_kib 1\n"), Some(0));
    let kernel = bench.kernel().await;
    assert_eq!((kernel.here, &kernel.boot_id, bench.shared().as_ref()), (true, &boot, Some(&boot)));
    let before = asked(&bench);
    let kernel = bench.kernel().await;
    assert_eq!((kernel.here, kernel.boot_id, asked(&bench)), (true, boot, before));
}

/// dockerd refuses the name while it makes a container for a call that was
/// dropped, and does not find that container yet.
#[tokio::test]
async fn a_probe_that_is_still_being_made_is_waited_for() {
    let bench = Bench::new("making").await;
    for nth in 1..=5 {
        bench.fake.fail("POST /containers/create", nth, When::Before, How::Status(409, "the name is in use"));
    }
    bench.routes().await.unwrap_or_else(|failure| panic!("{}", failure.message));
    assert!(bench.is_empty());
}

/// Whatever is lost, no helper runs on, and the next question is answered and
/// leaves nothing.
#[tokio::test]
async fn every_request_may_fail() {
    let bench = Bench::new("count").await;
    bench.routes().await.unwrap();
    let requests = bench.fake.requests().len();
    assert!(requests >= 6, "{:?}", bench.fake.requests());
    let ways = [(When::Before, How::Drop), (When::After, How::Drop), (When::Before, How::Status(500, "no"))];
    let cases = (1..=requests).flat_map(|nth| ways.iter().enumerate().map(move |(at, way)| (nth, at, way.clone())));
    futures_util::stream::iter(cases)
        .for_each_concurrent(8, |(nth, at, (when, how))| async move {
            let shown = format!("request {nth}, {when:?} {how:?}");
            let bench = Bench::new(&format!("{nth}-{at}")).await;
            bench.fake.fail("", nth, when, how);
            let failed = bench.routes().await.is_err();
            assert!(bench.fake.requests().len() >= nth, "{shown}: not asked");
            bench.routes().await.unwrap_or_else(|failure| panic!("{shown}, failed {failed}: {}", failure.message));
            assert!(bench.is_empty(), "{shown}");
        })
        .await;
}

#[test]
fn only_its_two_lines_tell_what_a_sender_found() {
    let read = |text: &str| reached_in(text.as_bytes());
    assert_eq!(read("ready 172.17.0.2:40000\nresult connected\n"), Some(true));
    let good = "ready 172.17.0.2:40000\nresult timeout\n";
    assert_eq!(read(good), Some(false));
    for end in 0..good.len() {
        assert_eq!(read(&good[..end]), None, "cut at {end}");
    }
    for (from, to) in [
        ("ready 172.17.0.2:40000\n", ""),
        ("172.17.0.2", "172.17.0"),
        ("172.17.0.2", "::1"),
        (":40000", ""),
        ("40000", "65536"),
        ("ready ", "ready  "),
        ("ready", "Ready"),
        ("\nresult", "\r\nresult"),
        ("\nresult", "\n\nresult"),
        ("timeout", "failed"),
        ("timeout", "timeout "),
        ("timeout\n", "timeout\nresult timeout\n"),
        ("timeout\n", "timeout\nresult connected\n"),
    ] {
        assert_eq!(read(&good.replacen(from, to, 1)), None, "{from:?} as {to:?}");
    }
}

#[tokio::test]
async fn connected_is_refused() {
    let bench = Bench::new("open").await;
    bench.isolation().await.unwrap();
    assert!(bench.is_empty());
    bench.fake.apart(false);
    let failure = bench.refused().await;
    assert_eq!(failure.code, "isolationMissing");
    assert!(failure.message.contains("service web") && failure.message.contains("iptables"), "{}", failure.message);
}

/// From the default bridge to the network of the service, and nothing else.
#[tokio::test]
async fn the_two_helpers_are_where_they_belong() {
    let bench = Bench::new("places").await;
    let network = bench.network().await;
    let bodies = bench.fake.create_bodies();
    bench.isolation().await.unwrap();
    let bodies = bench.fake.create_bodies().split_off(bodies.len());
    let shown = |body: &serde_json::Value| (body["Cmd"].clone(), body["HostConfig"]["NetworkMode"].clone());
    assert_eq!(bodies.len(), 2);
    assert_eq!(shown(&bodies[0]), (serde_json::json!(["receive", "9000"]), network.id.into()));
    let (command, mode) = shown(&bodies[1]);
    assert_eq!(mode, "bridge");
    let address: SocketAddrV4 = command[1].as_str().unwrap().parse().unwrap();
    assert!(Subnet::parse(&network.subnets[0]) == Subnet::new(*address.ip(), 16) && address.port() == 9000);
    assert_eq!((&command[0], &command[2]), (&"send".into(), &"4500".into()));
}

/// Whatever one of the two says or lacks, it is no block.
#[tokio::test]
async fn only_a_seen_timeout_passes() {
    let receivers = [
        ("", Some(1)),
        ("", Some(0)),
        ("ready 172.18.0.2\n", None),
        ("ready 172.18.0.2:9001\n", None),
        ("ready 172.18.0.2:9000", Some(0)),
        ("result timeout\n", None),
        (&"ready ".repeat(100), None),
        // It says so and is gone when the sender is done.
        ("ready 172.18.0.2:9000\n", Some(0)),
    ];
    let senders = [
        ("", 1),
        ("", 0),
        ("result timeout\n", 0),
        ("ready 172.17.0.2:40000\n", 0),
        ("ready 172.17.0.2:40000\nresult failed\n", 0),
        ("ready 172.17.0.2:40000\nresult timeout\n", 1),
        ("ready 172.17.0.2:40000\nresult connected\n", 1),
        ("ready 172.17.0.2:40000\nresult timeout", 0),
    ];
    let receivers = receivers.map(|(said, status)| ("receive", said.to_owned(), status));
    let senders = senders.map(|(said, status)| ("send", said.to_owned(), Some(status)));
    futures_util::stream::iter(receivers.into_iter().chain(senders).enumerate())
        .for_each_concurrent(4, |(nth, (role, said, status))| async move {
            let bench = Bench::new(&format!("seen-{nth}")).await;
            bench.fake.says(role, &said, status);
            let failure = bench.refused().await;
            assert_eq!(failure.code, "isolationUnknown", "{role} {said:?} {status:?}: {}", failure.message);
        })
        .await;
}

/// No answer comes either from the address of a receiver that is gone.
#[tokio::test]
async fn a_receiver_that_does_not_stay_is_no_block() {
    let bench = Arc::new(Bench::new("gone").await);
    let network = bench.network().await;
    let service = bench.service();
    let names = service.names();
    let receiver = names.name(&Object::ProbeReceiver);
    let sender = format!("POST /containers/create?name={}&", names.name(&Object::ProbeSender));
    for removed in [false, true] {
        let asked = bench.fake.requests().iter().filter(|one| one.starts_with(&sender)).count();
        bench.fake.fail(&sender, 1, When::Before, How::Hold);
        let gone = async {
            bench::until("the sender is made", async || {
                bench.fake.requests().iter().filter(|one| one.starts_with(&sender)).count() > asked
            })
            .await;
            match removed {
                false => bench.engine.stop(&receiver, Duration::ZERO).await.unwrap(),
                true => bench.engine.remove(&receiver).await.unwrap(),
            }
            bench.fake.release();
        };
        let (failure, ()) = tokio::join!(bench.refused(), gone);
        assert_eq!(failure.code, "isolationUnknown", "{}", failure.message);
    }

    // One that runs, in another network than the one that is asked about.
    let helper = |object| Helper::new(bench.service(), &bench.helper, object, "bridge");
    let elsewhere = helper(&Object::ProbeReceiver).command(vec!["receive".into(), RECEIVER_PORT.to_string()]);
    let unwanted = CancellationToken::new();
    let elsewhere = create(&bench.engine, &elsewhere, &unwanted).await.unwrap();
    bench.fake.says("send", "ready 172.17.0.3:40000\nresult timeout\n", Some(0));
    let reached = reaches(&bench.engine, &elsewhere, helper(&Object::ProbeSender), &network.id, &unwanted).await;
    assert!(matches!(reached, Err(Fault::Unanswered(_))), "{reached:?}");
}

#[tokio::test]
async fn no_bridge_is_refused() {
    let bench = Bench::new("no-bridge").await;
    let (network, described) = (bench.network().await, bench.engine.describe().await.unwrap());
    let passed = conditions(&bench.engine, &described, &network, BOOT).await.unwrap();
    assert_eq!((&passed.network_id, passed.boot_id.as_str()), (&network.id, BOOT));
    assert_eq!(passed.engine_version, "29.1.3");
    still(&bench.engine, &passed).await.unwrap();
    bench.fake.no_bridge();
    let failure = conditions(&bench.engine, &described, &network, BOOT).await.unwrap_err();
    assert_eq!(failure.code, "isolationUnknown");
    assert!(failure.message.contains("no default bridge"), "{}", failure.message);
    assert_eq!(still(&bench.engine, &passed).await.unwrap_err().code, "isolationUnknown");
}

/// How often the two helpers were made for `web`.
fn tried(bench: &bench::Bench) -> usize {
    let sender = bench.store.service("web").unwrap().names().name(&Object::ProbeSender);
    let request = format!("POST /containers/create?name={sender}&");
    bench.engine.requests().iter().filter(|one| one.starts_with(&request)).count()
}
fn passed(bench: &bench::Bench) -> Option<Passed> {
    bench.store.service("web").unwrap().holdings().unwrap().unwrap().isolation
}

#[tokio::test]
async fn new_bridge_is_checked() {
    let (bench, web) = bench::Bench::on("p-again").await;
    assert_eq!(tried(&bench), 1);
    let first = passed(&bench).unwrap();
    bench.stop("web").await.unwrap();
    bench.start("web").await.unwrap();
    assert_eq!((tried(&bench), passed(&bench).as_ref()), (1, Some(&first)));
    bench.stop("web").await.unwrap();
    bench.engine.off(true);
    bench.engine.on();
    bench.start("web").await.unwrap();
    assert_eq!(tried(&bench), 2);
    let second = passed(&bench).unwrap();
    assert_ne!(first.default_bridge_id, second.default_bridge_id);
    assert_eq!(Passed { default_bridge_id: first.default_bridge_id.clone(), ..second.clone() }, first);

    // Each of the others alone, too.
    let service = bench.store.service("web").unwrap();
    let mut times = 2;
    for other in [
        Passed { network_id: "another".into(), ..second.clone() },
        Passed { engine_version: "29.1.2".into(), ..second.clone() },
        Passed { boot_id: BOOT.into(), ..second.clone() },
        Passed { firewall: Some("another".into()), ..second.clone() },
    ] {
        bench.stop("web").await.unwrap();
        service.update_holdings(|holdings| holdings.isolation = Some(other)).unwrap();
        bench.start("web").await.unwrap();
        times += 1;
        assert_eq!((tried(&bench), passed(&bench).as_ref()), (times, Some(&second)));
    }
    bench::client(web).await.unwrap();
}

#[tokio::test]
async fn refusal_is_not_recorded() {
    let bench = bench::Bench::new("p-refused").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.engine.apart(false);
    for times in 1..=2 {
        let failure = bench.start("web").await.err().unwrap();
        assert!(failure.message.contains("does not keep networks apart"), "{}", failure.message);
        assert_eq!((tried(&bench), passed(&bench)), (times, None));
        // Its container was never started.
        assert_eq!(bench.container("web"), (false, Vec::new()));
        assert_eq!((bench.busy(), bench.promised("web")), (Vec::new(), false));
    }
    bench.engine.apart(true);
    bench.start("web").await.unwrap();
    bench::client(web).await.unwrap();
    assert!(passed(&bench).is_some());
}

/// The conditions of a pass come back after a refusal under others: that pass
/// says nothing any more.
#[tokio::test]
async fn a_refusal_ends_an_earlier_pass() {
    let (bench, _web) = bench::Bench::on("p-ends").await;
    bench.stop("web").await.unwrap();
    bench.engine.version("Version", "29.2.0".into());
    bench.engine.apart(false);
    bench.start("web").await.err().unwrap();
    bench.engine.version("Version", "29.1.3".into());
    let failure = bench.start("web").await.err().unwrap();
    assert!(failure.message.contains("does not keep networks apart"), "{}", failure.message);
    assert_eq!((tried(&bench), bench.container("web").1.len()), (3, 1));
}

/// The engine is started again, with another configuration, after it was tried
/// and before the service starts.
#[tokio::test]
async fn an_engine_that_was_started_again_starts_nothing() {
    let bench = bench::Bench::new("p-between").await;
    bench.add("db", &bench.app, "idleSeconds: 60").await;
    bench.add("web", &bench.app, "idleSeconds: 60\nconnects: [db]").await;
    let context = bench.context("web");
    let wake::Ready::Prepared(prepared) = wake::prepare(&context).await.unwrap() else { panic!("refused") };
    let promise = wake::admit(&context, &prepared).await.unwrap().unwrap();
    bench.engine.off(true);
    bench.engine.apart(false);
    bench.engine.on();
    let settings = crate::service::relay::Settings {
        name: "web".into(),
        targets: Vec::new(),
        protocol: prepared.spec.protocol,
        mesh: context.mesh.clone(),
    };
    let relay = crate::service::relay::Relay::new(settings, |_| {});
    let output = Default::default();
    let failure = wake::start(&context, &prepared, promise, &relay, &output, |_| {}).await.unwrap_err();
    assert_eq!(failure.code, "isolationUnknown", "{}", failure.message);
    assert_eq!((bench.busy(), bench.container("web")), (Vec::new(), (false, Vec::new())));
}

#[tokio::test]
async fn loopback_is_reached_only_when_a_connection_comes_here() {
    let bench = Bench::new("loopback").await;
    let site = bench.site().await;
    let ask = async || reaches_loopback(&site, bench.service()).await.unwrap();
    let sent = || bench.fake.create_bodies().iter().filter(|body| body["Cmd"][0] == "send").count();
    assert!(!ask().await && sent() == 0, "no address could lead here");
    bench.fake.rootless(false);
    assert!(!ask().await && sent() == 1);
    bench.fake.rootless(true);
    assert!(ask().await);
    // Another program has the port at that address.
    bench.fake.says("send", "ready 172.17.0.2:40000\nresult connected\n", Some(0));
    assert!(!ask().await && bench.is_empty());
}

/// RootlessKit was given another network (`--cidr`).
#[tokio::test]
async fn the_loopback_is_found_behind_any_network_of_a_rootless_engine() {
    let bench = Bench::new("cidr").await;
    bench.network().await;
    let targets = || -> Vec<String> {
        let sent = bench.fake.create_bodies().into_iter().filter(|body| body["Cmd"][0] == "send");
        let target = |body: serde_json::Value| body["Cmd"][1].as_str().unwrap().split_once(':').unwrap().0.to_owned();
        sent.map(target).collect()
    };
    let ask = async || reaches_loopback(&bench.site().await, bench.service()).await;
    bench.fake.rootless_in(Ipv4Addr::new(10, 0, 3, 0), true);
    assert!(!ask().await.unwrap() && targets().is_empty(), "it does not say that it is rootless");
    bench.fake.info("SecurityOptions", serde_json::json!(["name=rootless"]));
    assert!(ask().await.unwrap());
    // Not the networks of the engine itself.
    assert_eq!(targets(), ["10.0.3.2"]);
    bench.fake.rootless_in(Ipv4Addr::new(10, 0, 3, 0), false);
    assert!(!ask().await.unwrap() && bench.is_empty());

    // Several, of which one leads here.
    bench.fake.rootless_in(Ipv4Addr::new(10, 0, 3, 0), true);
    let routes = ["10.0.5.0/24", "10.0.4.0/24", "10.0.3.0/24", "10.0.6.0/24"].map(|route| format!("route {route}\n"));
    bench.fake.says("routes", &format!("{}end\n", routes[..3].concat()), Some(0));
    assert!(ask().await.unwrap() && bench.is_empty());
    assert_eq!(targets().len(), 5);
    // One more than are tried: what was not tried is not known.
    bench.fake.says("routes", &format!("{}end\n", routes.concat()), Some(0));
    assert!(ask().await.unwrap());
    bench.fake.rootless_in(Ipv4Addr::new(10, 0, 3, 0), false);
    let failure = ask().await.unwrap_err();
    assert!(failure.message.contains("4 networks, and only 3 were tried"), "{}", failure.message);
    assert!(targets().len() == 11 && bench.is_empty());

    // At once: the time is that of one.
    bench.fake.says("send", "", None);
    let site = bench.site().await;
    tokio::select! {
        done = reaches_loopback(&site, bench.service()) => panic!("nobody answered: {done:?}"),
        _ = bench::until("three senders", async || bench.fake.snapshot().containers.len() == 3) => {}
    }
    bench.engine.making.close();
    tokio::time::timeout(Duration::from_secs(5), bench.engine.making.wait()).await.unwrap();
    assert!(bench.is_empty());
}

#[test]
fn a_gateway_is_the_second_address_of_a_network_that_is_not_the_engines() {
    let of = |routes: &[&str]| routes.iter().map(|route| Subnet::parse(route).unwrap()).collect::<Vec<_>>();
    let all = of(&["0.0.0.0/0", "0.0.0.0/1", "127.0.0.0/8", "127.0.0.1/32", "10.7.0.0/16", "10.7.0.100/32", "10.9.0.0/31",
        "172.17.0.0/16", "172.17.0.1/32", "10.7.0.0/16", "10.0.2.0/24", "10.8.0.4/30"]);
    let own = of(&["172.17.0.0/16"]);
    let found = |routes: &[Subnet], own: Option<&[Subnet]>| -> Vec<_> {
        gateways(routes, own).iter().map(Ipv4Addr::to_string).collect()
    };
    assert_eq!(found(&all, Some(&own)), ["10.0.2.2", "10.7.0.2", "10.8.0.6"]);
    assert_eq!(found(&all, None), ["10.0.2.2"]);
    assert_eq!(found(&of(&["10.7.0.0/16"]), None), [""; 0]);
    // The usual one is tried whatever has it, as with an engine of any other kind.
    assert_eq!(found(&of(&["10.0.2.0/24"]), Some(&of(&["10.0.2.0/24"]))), ["10.0.2.2"]);
}

/// Who asked is dropped at any request, as when a wake is given up: what the
/// engine still makes is removed all the same, and `making` ends after that.
#[tokio::test]
async fn a_probe_that_is_given_up_leaves_nothing() {
    let count = Bench::new("drop").await;
    let network = count.network().await;
    let before = count.fake.requests().len();
    isolation(&count.engine, count.service(), &count.helper, &network).await.unwrap();
    let requests = count.fake.requests().len() - before;
    assert!(requests > 10, "{:?}", count.fake.requests());
    futures_util::stream::iter(1..=requests)
        .for_each_concurrent(8, |nth| async move {
            let bench = Bench::new(&format!("drop-{nth}")).await;
            let network = bench.network().await;
            let before = bench.fake.requests().len();
            bench.fake.fail("", nth, When::Before, How::Slow(Duration::from_millis(400)));
            tokio::select! {
                done = isolation(&bench.engine, bench.service(), &bench.helper, &network) => panic!("request {nth} was not asked: {done:?}"),
                _ = bench::until("the request", async || bench.fake.requests().len() >= before + nth) => {}
            }
            bench.engine.making.close();
            tokio::time::timeout(Duration::from_secs(5), bench.engine.making.wait()).await.unwrap();
            assert!(bench.is_empty(), "request {nth}: {:?}", bench.fake.snapshot().containers);
        })
        .await;
}

/// Nothing that is lost on the way to an engine makes a pass of one that keeps
/// nothing apart, and no helper stays.
#[tokio::test]
async fn no_fault_makes_a_pass() {
    let count = Bench::new("none").await;
    let network = count.network().await;
    count.fake.apart(false);
    let before = count.fake.requests().len();
    isolation(&count.engine, count.service(), &count.helper, &network).await.unwrap_err();
    let requests = count.fake.requests().len() - before;
    let ways = [(When::Before, How::Drop), (When::After, How::Drop), (When::Before, How::Status(500, "no"))];
    let cases = (1..=requests).flat_map(|nth| ways.iter().enumerate().map(move |(at, way)| (nth, at, way.clone())));
    futures_util::stream::iter(cases)
        .for_each_concurrent(8, |(nth, at, (when, how))| async move {
            let bench = Bench::new(&format!("none-{nth}-{at}")).await;
            let network = bench.network().await;
            bench.fake.apart(false);
            bench.fake.fail("", nth, when, how);
            let again = || isolation(&bench.engine, bench.service(), &bench.helper, &network);
            assert!(again().await.is_err(), "request {nth}, {at}");
            assert_eq!(again().await.unwrap_err().code, "isolationMissing", "request {nth}, {at}");
            assert!(bench.is_empty(), "request {nth}, {at}");
            bench.fake.apart(true);
            again().await.unwrap();
        })
        .await;
}

/// `HAMN_ENGINE_TEST_SOCKET`: the socket of an engine whose kernel this test
/// runs on. `HAMN_HELPER_TEST_IMAGE`: an image in it with the helper.
/// `HAMN_ENGINE_TEST_ROUTE`: a range that is only in another table than `main`.
#[tokio::test]
#[ignore = "run with a Docker Engine by hand: it makes containers in it and removes them again"]
async fn a_real_engine_answers() {
    let variable = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let engine = Engine::new(Reach::Place(Place::Unix(variable("HAMN_ENGINE_TEST_SOCKET")))).unwrap();
    let (home, helper) = (TestHome::new("p-real"), variable("HAMN_HELPER_TEST_IMAGE"));
    home.add("web", TestHome::CONFIG);
    let service = home.store.service("web").unwrap();
    let kernel = kernel(&engine, service, &helper).await.unwrap();
    assert_eq!((kernel.here, kernel.boot_id), (true, clock::boot().unwrap()));
    let machine = machine(&engine, service, &helper).await.unwrap();
    let here = std::fs::read_to_string("/proc/meminfo").unwrap();
    let here = here
        .lines()
        .find_map(|line| line.strip_prefix("MemAvailable:")?.strip_suffix("kB")?.trim().parse::<u64>().ok());
    let apart = machine.available_bytes.abs_diff(here.unwrap() * 1024);
    assert!(apart < 256 << 20, "{apart} bytes apart");
    let routes = routes(&engine, service, &helper).await.unwrap();
    for there in ["127.0.0.0/8", "172.17.0.0/16", &variable("HAMN_ENGINE_TEST_ROUTE")] {
        assert!(routes.contains(&Subnet::parse(there).unwrap()), "{there} in {routes:?}");
    }
    let left = engine.container(&service.names().name(&Object::ProbeReader)).await.unwrap();
    assert!(left.is_none());
}
