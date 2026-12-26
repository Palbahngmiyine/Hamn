//! Real engines with every configuration that decides whether networks are kept
//! apart: one dockerd for each test, as root, with folder, containerd, bridges
//! and firewall of its own. It is in a network namespace, so the engine and the
//! network of this computer are not touched, and what is there of firewall
//! rules is what this dockerd made: a new namespace is a computer after a start.
//!
//! What `wake::prepare` answers is compared with what really gets from the
//! network of one service to that of another.
//!
//! `HAMN_LX_DISPOSABLE=1` says that this computer may be used so. It needs
//! `sudo` without a password, dockerd, and a build with the helper kit.
use super::*;
use crate::service::{
    engine::Engines,
    mesh::Mesh,
    store::{Holdings, Place, Store, TestHome},
    wake::{self, Context, bench::Bench},
};
use serde_json::{Value, json};
use std::{
    fs,
    io::BufRead,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
};

fn root(words: &[&str]) -> Command {
    let mut command = Command::new("sudo");
    command.arg("-n").args(words);
    command
}
fn does(command: &mut Command) -> String {
    let done = command.output().unwrap();
    assert!(done.status.success(), "{command:?}: {}", String::from_utf8_lossy(&done.stderr));
    String::from_utf8(done.stdout).unwrap()
}

struct Daemon {
    folder: PathBuf,
    /// It holds the namespaces while no dockerd runs.
    holder: Child,
    pid: String,
    dockerd: Option<Child>,
    keep: bool,
}
impl Daemon {
    fn new(folder: PathBuf) -> Self {
        assert_eq!(std::env::var("HAMN_LX_DISPOSABLE").as_deref(), Ok("1"), "HAMN_LX_DISPOSABLE=1 is not set");
        fs::create_dir_all(&folder).unwrap();
        // Without the containerd of this computer, dockerd starts one.
        let hold = "mount -t tmpfs tmpfs /run/containerd && ip link set lo up && echo $$ && exec sleep 900";
        let mut holder =
            root(&["unshare", "--net", "--mount", "sh", "-c", hold]).stdout(Stdio::piped()).spawn().unwrap();
        let mut pid = String::new();
        std::io::BufReader::new(holder.stdout.take().unwrap()).read_line(&mut pid).unwrap();
        Self { folder, holder, pid: pid.trim().into(), dockerd: None, keep: false }
    }
    fn of(test: &str) -> Self {
        Self::new(std::env::temp_dir().join(format!("hamn-{test}-{}", std::process::id())))
    }
    fn socket(&self) -> String {
        self.folder.join("docker.sock").to_str().unwrap().into()
    }
    fn docker(&self, words: &[&str]) -> String {
        does(Command::new("docker").args(["--host", &format!("unix://{}", self.socket())]).args(words))
    }
    fn stop(&mut self) {
        let Some(mut dockerd) = self.dockerd.take() else { return };
        let pid = fs::read_to_string(self.folder.join("pid")).unwrap_or_default();
        let _ = root(&["kill", pid.trim()]).status();
        let _ = dockerd.wait();
    }
    /// Again with this configuration, in the same namespaces.
    async fn start(&mut self, configuration: Value) {
        self.stop();
        let at = |name: &str| self.folder.join(name).to_str().unwrap().to_owned();
        fs::write(at("daemon.json"), configuration.to_string()).unwrap();
        let log = fs::File::options().create(true).append(true).open(at("log")).unwrap();
        // SAFETY: it has no conditions and cannot fail.
        let group = unsafe { libc::getgid() }.to_string();
        let dockerd = root(&["nsenter", "--target", &self.pid, "--net", "--mount", "dockerd"])
            .args(["--config-file", &at("daemon.json"), "--data-root", &at("data"), "--exec-root", &at("exec")])
            .args(["--pidfile", &at("pid"), "--group", &group, "--host", &format!("unix://{}", self.socket())])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn();
        self.dockerd = Some(dockerd.unwrap());
        let engine = Engines::default().engine(&Place::Unix(self.socket())).unwrap();
        for _ in 0..300 {
            if engine.describe().await.is_ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("dockerd does not answer: {}", fs::read_to_string(at("log")).unwrap());
    }
    /// Container `name` on the default bridge, which runs until it is removed.
    fn runs(&self, name: &str) {
        let import = format!(
            "tar -chf - -C / usr/bin/sleep $(ldd /usr/bin/sleep | grep -o '/lib[^ ]*') 2>/dev/null | docker --host unix://{} import - sleep",
            self.socket()
        );
        does(Command::new("sh").args(["-c", &import]));
        self.docker(&["run", "--detach", "--pull", "never", "--name", name, "sleep", "/usr/bin/sleep", "900"]);
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        if self.dockerd.is_some() {
            let _ = Command::new("sh")
                .args(["-c", "docker -H \"$0\" ps -aq | xargs -r docker -H \"$0\" rm -f"])
                .arg(format!("unix://{}", self.socket()))
                .output();
        }
        self.stop();
        let _ = root(&["kill", &self.pid]).status();
        let _ = self.holder.wait();
        if !self.keep {
            let _ = root(&["rm", "-rf", self.folder.to_str().unwrap()]).status();
        }
    }
}

/// Services on the engine of `daemon`, registered as `vm apply` leaves them.
struct Services {
    store: Arc<Store>,
    socket: String,
}
impl Services {
    fn of(daemon: &Daemon) -> Self {
        let home = daemon.folder.join("home");
        fs::create_dir_all(&home).unwrap();
        Self { store: TestHome::store_at(&home), socket: daemon.socket() }
    }
    fn context(&self, name: &str) -> Context {
        Context {
            store: self.store.clone(),
            engines: Engines::default(),
            mesh: Mesh::Sockets(self.store.clone()),
            name: name.into(),
            making: Default::default(),
        }
    }
    /// Its program is that of the helper, since none of them is started.
    async fn add(&self, name: &str) {
        let (context, place) = (self.context(name), Place::Unix(self.socket.clone()));
        let service = context.service();
        let described = context.engines.engine(&place).unwrap().describe().await.unwrap();
        let first = Holdings {
            schema_version: 1,
            home: self.store.home.to_string(),
            place,
            engine_id: described.id,
            opener: None,
            volume: None,
            network_id: None,
            containers: Default::default(),
            built_images: Default::default(),
            root_disk_lost_ms: None,
            shared_kernel: None,
            isolation: None,
            not_applied: Vec::new(),
        };
        service.set_first_holdings(&first).unwrap();
        let helper = wake::site(&context).await.unwrap().helper;
        let address = format!("127.0.0.1:{}", 18_200 + name.as_bytes()[0] as u16).parse().unwrap();
        service.set_config(&Bench::config(&helper, address, 7, "idleSeconds: 60")).unwrap();
    }
    /// Whether `prepare` would let it start, or the code of the refusal; and
    /// what it leaves. Its time is printed.
    async fn prepare(&self, name: &str) -> std::result::Result<(), String> {
        let context = self.context(name);
        let begun = Instant::now();
        let prepared = wake::prepare(&context).await.map(|ready| match ready {
            wake::Ready::Prepared(prepared) => prepared,
            wake::Ready::Refused { refusal, .. } => panic!("{refusal}"),
        });
        println!("{name}: {:?} ms, {:?}", begun.elapsed().as_millis(), prepared.as_ref().err());
        assert_eq!(self.passed(name).as_ref(), prepared.as_ref().ok().map(|prepared| &prepared.isolation));
        let (engine, _) = wake::reach(&context).await.unwrap();
        for there in engine.containers(&self.store.home.label()).await.unwrap() {
            assert!(!there.running && there.name.contains(".service."), "{} is left", there.name);
        }
        prepared.map(drop).map_err(|failure| failure.code)
    }
    fn passed(&self, name: &str) -> Option<Passed> {
        self.store.service(name).unwrap().holdings().unwrap().unwrap().isolation
    }
    /// Whether a container in the network of `from` gets through to one in that
    /// of `to`.
    async fn reaches(&self, from: &str, to: &str) -> bool {
        let site = wake::site(&self.context(from)).await.unwrap();
        let network = |name| self.store.service(name).unwrap().holdings().unwrap().unwrap().network_id.unwrap();
        // Their names are those of `from`; no probe of it runs now.
        let helper = |object, network: &str| {
            Helper::new(self.store.service(from).unwrap(), &site.helper, object, network)
        };
        let (to, unwanted) = (network(to), CancellationToken::new());
        let receiver =
            helper(&Object::ProbeReceiver, &to).command(vec!["receive".into(), RECEIVER_PORT.to_string()]);
        let receiver = create(&site.engine, &receiver, &unwanted).await.unwrap();
        let sender = helper(&Object::ProbeSender, &network(from));
        let reached = super::reaches(&site.engine, &receiver, sender, &to, &unwanted).await;
        site.engine.remove(&receiver).await.unwrap();
        reached.unwrap()
    }
}
fn missing() -> std::result::Result<(), String> {
    Err("isolationMissing".into())
}

/// Checks 15-40, 15-45, 15-47 and 15-48.
#[tokio::test]
#[ignore = "HAMN_LX_DISPOSABLE=1: it runs a dockerd as root"]
async fn isolation() {
    let mut daemon = Daemon::of("isolation");
    daemon.start(json!({"iptables": false})).await;
    let services = Services::of(&daemon);
    for name in ["a", "b"] {
        services.add(name).await;
        assert_eq!(services.prepare(name).await, missing());
    }
    assert!(services.reaches("a", "b").await);
    // Not from a record: the refusal is no answer for the next time.
    assert_eq!(services.prepare("a").await, missing());

    daemon.start(json!({})).await;
    assert_eq!(services.prepare("a").await, Ok(()));
    let first = services.passed("a").unwrap();
    assert!(!services.reaches("b", "a").await);
    assert_eq!(services.prepare("a").await, Ok(()));
    assert_eq!(services.passed("a").as_ref(), Some(&first));

    daemon.start(json!({})).await;
    assert_eq!(services.prepare("a").await, Ok(()));
    assert_ne!(services.passed("a").unwrap().default_bridge_id, first.default_bridge_id);

    daemon.start(json!({"bridge": "none"})).await;
    assert_eq!(services.prepare("a").await, Err("isolationUnknown".into()));

    daemon.start(json!({})).await;
    assert_eq!(services.prepare("a").await, Ok(()));
}

/// Check 15-41: the rules of an earlier configuration are still in the kernel
/// and know nothing of the network of a new service.
#[tokio::test]
#[ignore = "HAMN_LX_DISPOSABLE=1: it runs a dockerd as root"]
async fn isolation_old_rules() {
    let mut daemon = Daemon::of("old-rules");
    daemon.start(json!({})).await;
    let services = Services::of(&daemon);
    services.add("a").await;
    assert_eq!(services.prepare("a").await, Ok(()));
    daemon.start(json!({"iptables": false})).await;
    services.add("b").await;
    assert_eq!(services.prepare("b").await, missing());
    assert!(services.reaches("a", "b").await);
    // The network of `a` still has its rules.
    assert_eq!(services.prepare("a").await.is_ok(), !services.reaches("b", "a").await);
}

/// Check 15-43: the default bridge stays the same one over a restart of the
/// engine, so that what is recorded of a service that was there holds.
#[tokio::test]
#[ignore = "HAMN_LX_DISPOSABLE=1: it runs a dockerd as root"]
async fn isolation_live_restore() {
    let mut daemon = Daemon::of("live-restore");
    daemon.start(json!({"live-restore": true})).await;
    let services = Services::of(&daemon);
    services.add("a").await;
    assert_eq!(services.prepare("a").await, Ok(()));
    let passed = services.passed("a").unwrap();
    daemon.runs("other");
    daemon.start(json!({"live-restore": true, "iptables": false})).await;
    assert_eq!(daemon.docker(&["inspect", "--format", "{{.State.Running}}", "other"]).trim(), "true");
    services.add("b").await;
    assert_eq!(services.prepare("b").await, missing());
    assert_eq!(services.prepare("a").await, Ok(()));
    assert_eq!(services.passed("a").unwrap(), passed);
    assert!(services.reaches("a", "b").await && !services.reaches("b", "a").await);

    daemon.start(json!({"live-restore": true})).await;
    assert_eq!(services.prepare("b").await, Ok(()));
    assert!(!services.reaches("a", "b").await);
}

/// Check 15-44. A network keeps the mode with which it was made.
#[tokio::test]
#[ignore = "HAMN_LX_DISPOSABLE=1: it runs a dockerd as root"]
async fn isolation_nat_unprotected() {
    let mut daemon = Daemon::of("unprotected");
    let mode = json!({"com.docker.network.bridge.gateway_mode_ipv4": "nat-unprotected"});
    daemon.start(json!({"default-network-opts": {"bridge": mode}})).await;
    let services = Services::of(&daemon);
    for name in ["a", "b"] {
        services.add(name).await;
        assert_eq!(services.prepare(name).await, missing());
    }
    assert!(services.reaches("a", "b").await);
    daemon.start(json!({})).await;
    assert_eq!(services.prepare("a").await, missing());
    daemon.docker(&["network", "rm", &services.store.service("a").unwrap().names().name(&Object::Network)]);
    assert_eq!(services.prepare("a").await, Ok(()));
    assert!(!services.reaches("b", "a").await);
}

/// Check 15-42, in two calls with the same `HAMN_LX_REBOOT`, a folder that
/// stays over a restart of the computer: the first makes it and records a pass,
/// the second, after the restart, finds an engine that makes no rules.
#[tokio::test]
#[ignore = "HAMN_LX_DISPOSABLE=1: it runs a dockerd as root, and asks for a restart of this computer"]
async fn isolation_after_reboot() {
    let folder = PathBuf::from(std::env::var("HAMN_LX_REBOOT").expect("HAMN_LX_REBOOT: a folder to make"));
    let (before, now) = (folder.join("boot"), clock::boot().unwrap());
    let first = !Path::new(&before).exists();
    let mut daemon = Daemon::new(folder);
    if first {
        daemon.start(json!({})).await;
        let services = Services::of(&daemon);
        services.add("a").await;
        services.add("b").await;
        assert_eq!((services.prepare("a").await, services.prepare("b").await), (Ok(()), Ok(())));
        fs::write(&before, &now).unwrap();
        daemon.keep = true;
        println!("now start this computer again, and call this once more");
        return;
    }
    daemon.keep = true;
    assert_ne!(fs::read_to_string(&before).unwrap(), now, "this computer was not started again");
    daemon.keep = false;
    daemon.start(json!({"iptables": false})).await;
    let services = Services::of(&daemon);
    assert_eq!(services.passed("a").unwrap().boot_id, fs::read_to_string(&before).unwrap());
    assert_eq!((services.prepare("a").await, services.prepare("b").await), (missing(), missing()));
    assert!(services.reaches("a", "b").await);
}
