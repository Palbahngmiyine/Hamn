//! What a helper says, from the fake engine and, by hand, from a real one.
use super::*;
use crate::service::{
    engine::Reach,
    fake_engine::{FakeEngine, How, When},
    store::{Place, TestHome},
};
use futures_util::StreamExt;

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
        let body =
            ContainerCreateBody { labels: Some(labels), ..body(self.service(), &self.helper, "receive", "none") };
        self.engine.create(&self.name(), body).await.unwrap().0
    }
}

#[test]
fn the_helper_may_only_read() {
    let home = TestHome::new("p-body");
    let service = home.store.service("web").unwrap();
    let body = body(service, "sha256:1", "routes", "host");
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
    let ours = body(bench.service(), &bench.helper, "routes", "host").labels.unwrap();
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
    assert!(requests > 6, "{:?}", bench.fake.requests());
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
