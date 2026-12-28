//! Services in a fake engine whose addresses this process keeps: what the tests
//! of a run, of a switch and of a replacement share.
use super::*;
use crate::service::{
    address::{Opener, Openers},
    admission, commands, driver,
    fake_engine::{FakeEngine, Image},
    policy::MachineLimits,
    resident::{self, Host as Resident},
    store::{Kind, On, Outcome, Place, TestHome},
    switch::{self, Purpose, Started},
    wsl::tests::Installed,
};
use std::{
    net::SocketAddr,
    sync::atomic::{AtomicU32, Ordering},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};

/// How long a service has to answer where a test waits for the end of that. The
/// others have the time of the product, whatever else this computer does.
pub const HURRY: u64 = 2000;
fn limits(ready_ms: u64) -> MachineLimits {
    MachineLimits { ready_ms, stop_ms: 1500, force_stop_ms: 1500, hold_ms: 100, ..driver::LIMITS }
}

/// Nobody listens there, and nobody is given it before the test does: a port
/// that the system chooses it can give to the client of another test as well.
pub fn free_address() -> SocketAddr {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let port = 20_000 + (std::process::id() * 61 + NEXT.fetch_add(1, Ordering::Relaxed)) % 12_000;
        let address = SocketAddr::from(([127, 0, 0, 1], port as u16));
        if std::net::TcpListener::bind(address).is_ok() {
            return address;
        }
    }
}

pub struct Bench {
    pub engine: FakeEngine,
    /// The ID of the image `app`, whose behaviour `FakeEngine::app` changes.
    pub app: String,
    pub store: Arc<Store>,
    pub openers: Openers,
    pub host: Arc<Resident>,
    pub engines: Engines,
    pub home: TestHome,
    /// Of what is registered; `None`: that of `TestHome::add`.
    pub place: Option<Place>,
}
fn second_place() -> Place {
    Place::Unix("/second/docker.sock".into())
}
impl Bench {
    /// With the service `web` of the image `app`, which runs.
    pub async fn on(label: &str) -> (Self, SocketAddr) {
        let bench = Self::new(label).await;
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        bench.start("web").await.unwrap();
        (bench, web)
    }
    pub async fn new(label: &str) -> Self {
        Self::within(label, driver::LIMITS.ready_ms).await
    }
    pub async fn within(label: &str, ready_ms: u64) -> Self {
        let engine = FakeEngine::start().await;
        let engines = engine.engines();
        Self::of(label, ready_ms, engine, engines)
    }
    /// Two homes of one engine.
    pub async fn two_homes(label: &str) -> (Self, Self) {
        let engine = FakeEngine::start().await;
        let (engines, same) = (engine.engines(), engine.same());
        let one = Self::of(label, driver::LIMITS.ready_ms, engine, engines.clone());
        (one, Self::of(&format!("{label}-b"), driver::LIMITS.ready_ms, same, engines))
    }
    /// With a second engine, for `add_beside`.
    pub async fn beside(label: &str, second: &FakeEngine) -> Self {
        let engine = FakeEngine::start().await;
        let engines = Engines { besides: vec![(second_place(), second.address())], ..engine.engines() };
        Self::of(label, driver::LIMITS.ready_ms, engine, engines)
    }
    /// On Windows, in the engine of the distribution `Ubuntu`, which is on.
    pub async fn in_wsl(label: &str) -> (Self, Arc<Installed>) {
        Self::in_wsl_beside(label, Vec::new()).await
    }
    /// The same with other places, which its resident process reaches as well.
    pub async fn in_wsl_beside(label: &str, besides: Vec<(Place, SocketAddr)>) -> (Self, Arc<Installed>) {
        let engine = FakeEngine::start().await;
        let (installed, windows) = Installed::new(&[("Ubuntu", 2)]);
        installed.turn("Ubuntu", true);
        let engines = Engines { windows, besides, ..engine.engines() };
        let mut bench = Self::at(TestHome::of_windows(label), driver::LIMITS.ready_ms, engine, engines);
        bench.place = Some(Place::Wsl { distribution: "Ubuntu".into(), socket: "/var/run/docker.sock".into() });
        (bench, installed)
    }
    fn of(label: &str, ready_ms: u64, engine: FakeEngine, engines: Engines) -> Self {
        Self::at(TestHome::new(label), ready_ms, engine, engines)
    }
    fn at(home: TestHome, ready_ms: u64, engine: FakeEngine, engines: Engines) -> Self {
        let app = engine.image("app", Image::default());
        let store = home.store.clone();
        let host = Resident::new(store.clone(), engines.clone(), limits(ready_ms));
        let openers = Openers { instead: Some(Opener::Here(host.clone())) };
        Self { engine, app, store, openers, host, engines, home, place: None }
    }
    pub fn context(&self, name: &str) -> Context {
        Context {
            store: self.store.clone(),
            engines: self.engines.clone(),
            mesh: Mesh::Sockets(self.store.clone()),
            name: name.into(),
            making: Default::default(),
        }
    }
    /// config.yaml of a service of 128 MiB with the image of this ID; `lines`
    /// are further keys. Without idleSeconds in them it never sleeps.
    pub fn config(id: &str, address: SocketAddr, number: u32, lines: &str) -> String {
        format!(
            "kind: Service\nimage: {{profile: default, reference: app}}\nport: 80\nlisten: \"{address}\"\n\
             protocol: tcp\ncpus: 1\nmemoryMiB: 128\nrootGiB: 1\n{lines}\n\
             stored:\n  imageId: \"{id}\"\n  rootDisk: \"root-{number}.img\"\n"
        )
    }
    /// Registers it, with its container and closed. Its address, which is free.
    pub async fn add(&self, name: &str, id: &str, lines: &str) -> SocketAddr {
        let free = self.register(name, id, lines).await;
        self.make(name, &self.store.service(name).unwrap().spec().unwrap().unwrap()).await;
        free
    }
    /// The same in the engine of `beside`.
    pub async fn add_beside(&self, name: &str, id: &str, lines: &str) -> SocketAddr {
        let free = self.record(Some(second_place()), name, id, lines).await;
        self.make(name, &self.store.service(name).unwrap().spec().unwrap().unwrap()).await;
        free
    }
    /// The records alone, with nothing in the engine.
    pub async fn register(&self, name: &str, id: &str, lines: &str) -> SocketAddr {
        self.record(self.place.clone(), name, id, lines).await
    }
    async fn record(&self, place: Option<Place>, name: &str, id: &str, lines: &str) -> SocketAddr {
        let free = free_address();
        self.home.add(name, &Self::config(id, free, 7, lines));
        let context = self.context(name);
        let service = context.service();
        let place = place.unwrap_or_else(|| service.holdings().unwrap().unwrap().place);
        let described = self.engines.engine(&place).unwrap().describe().await.unwrap();
        service.update_holdings(|holdings| (holdings.place, holdings.engine_id) = (place, described.id)).unwrap();
        free
    }
    /// Tag and container of a version, as `vm apply` makes them.
    pub async fn make(&self, name: &str, spec: &Spec) -> Site {
        let context = self.context(name);
        let site = site(&context).await.unwrap();
        let tag = context.service().names().image_tag(&spec.image_id).unwrap();
        site.engine.tag(&spec.image_id, &tag).await.unwrap();
        if spec.data_mount.is_some() {
            objects::register_volume(&site.engine, context.service(), 1).await.unwrap();
        }
        objects::create(&site, context.service(), spec).await.unwrap();
        site
    }
    /// Its address, as a login opens it: nothing runs yet.
    pub async fn open(&self, name: &str) {
        let service = self.store.service(name).unwrap();
        service.update_holdings(|holdings| holdings.opener = Some(Kind::Resident)).unwrap();
        self.openers.instead.as_ref().unwrap().open(service, &service.spec().unwrap().unwrap()).await.unwrap();
    }
    pub async fn start(&self, name: &str) -> Result<Started> {
        self.start_until(name, &CancellationToken::new()).await
    }
    pub async fn start_until(&self, name: &str, cancel: &CancellationToken) -> Result<Started> {
        let settings = admission::recorded(self.store.service(name)?)?;
        switch::bring_up(&self.context(name), &self.openers, Purpose::Start, &settings, cancel).await
    }
    pub async fn stop(&self, name: &str) -> Result<()> {
        commands::stop(&self.context(name), &self.openers, &CancellationToken::new()).await.map(drop)
    }
    /// `None`: its address is closed.
    pub async fn report(&self, name: &str) -> Option<driver::Report> {
        let report = self.host.command(resident::Command::Status { service: name.into() }).await.ok()?;
        Some(serde_json::from_value(report).unwrap())
    }
    /// Its container begins: before that a run only waits and prepares.
    pub async fn begins(&self, name: &str) {
        until("its container begins", async || {
            self.report(name).await.is_some_and(|report| report.state == "starting" && report.counts.is_some())
        })
        .await;
    }
    pub async fn is_asleep(&self, name: &str) -> bool {
        self.report(name).await.is_some_and(|report| report.state.is_empty())
    }
    pub fn outcome(&self, name: &str) -> Option<Outcome> {
        self.store.service(name).unwrap().read(Record::Outcome).unwrap()
    }
    pub fn promised(&self, name: &str) -> bool {
        self.store.service(name).unwrap().read::<On>(Record::On).unwrap().is_some()
    }
    /// What each start of its container left in the root disk; whether it runs.
    pub fn container(&self, name: &str) -> (bool, Vec<String>) {
        let service = self.store.service(name).unwrap();
        let container = service.names().name(&Object::Service(service.spec().unwrap().unwrap().number));
        self.engine.snapshot().containers.remove(&container).unwrap_or_default()
    }
    /// Containers of the engine that run, or that no service needs while it is
    /// off: helpers and probes, also those that were made and never started.
    pub fn busy(&self) -> Vec<String> {
        let is_a_service = |name: &str| name.split('.').nth(3) == Some("service");
        let containers = self.engine.snapshot().containers;
        containers.into_iter().filter(|(name, (running, _))| *running || !is_a_service(name)).map(|(name, _)| name).collect()
    }
    pub async fn docker(&self, name: &str) -> Engine {
        reach(&self.context(name)).await.unwrap().0
    }
}
/// A client whose connection the service has answered.
pub async fn client(address: SocketAddr) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect(address).await?;
    stream.write_all(b"ping").await?;
    let mut answer = [0; 4];
    let read = tokio::time::timeout(Duration::from_secs(20), stream.read_exact(&mut answer));
    read.await.map_err(|_| std::io::ErrorKind::TimedOut)??;
    assert_eq!(&answer, b"ping");
    Ok(stream)
}
/// Within 20 s; `what` names it when it does not come.
pub async fn until(what: &str, mut is_so: impl AsyncFnMut() -> bool) {
    for _ in 0..1000 {
        if is_so().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("not within 20 s: {what}");
}
