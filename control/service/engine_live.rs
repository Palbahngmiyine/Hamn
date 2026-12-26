//! The engine against a real one, whose rules the other tests take for granted.
//! `HAMN_ENGINE_TEST_SOCKET` is its socket, `HAMN_ENGINE_TEST_IMAGE` an image
//! in it with `/bin/sh`, `sleep` and `cat`; nothing is pulled. Everything that
//! it makes has a label and a name of its own and is removed, also after a
//! failure.
use super::*;
use std::time::Instant;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const LABEL: &str = "hamn-live-test";
const MIB: i64 = 1 << 20;

struct Live {
    engine: Engine,
    image: String,
    label: String,
}
impl Live {
    fn name(&self, what: &str) -> String {
        format!("{LABEL}-{}-{what}", std::process::id())
    }
    fn labels(&self) -> HashMap<String, String> {
        HashMap::from([(LABEL.into(), std::process::id().to_string())])
    }
    fn body(&self, script: &str) -> ContainerCreateBody {
        ContainerCreateBody {
            image: Some(self.image.clone()),
            entrypoint: Some(vec!["/bin/sh".into(), "-c".into()]),
            cmd: Some(vec![script.into()]),
            labels: Some(self.labels()),
            open_stdin: Some(true),
            stdin_once: Some(true),
            host_config: Some(bollard::models::HostConfig {
                memory: Some(64 * MIB),
                memory_swap: Some(64 * MIB),
                network_mode: Some("none".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }
    async fn make(&self, what: &str, script: &str) -> String {
        self.engine.create(&self.name(what), self.body(script)).await.unwrap().0
    }
    async fn clear(&self) {
        for container in self.engine.containers(&self.label).await.unwrap() {
            self.engine.remove(&container.id).await.unwrap();
        }
        for network in self.engine.networks(Some(&self.label)).await.unwrap() {
            self.engine.remove_network(&network.id).await.unwrap();
        }
        self.engine.remove_volume(&self.name("volume")).await.unwrap();
        self.engine.untag(&self.name("tag:1")).await.unwrap();
    }
}

#[tokio::test]
#[ignore = "run with a Docker Engine by hand: it makes containers, a network and a volume in it and removes them again"]
async fn a_real_engine_keeps_the_rules() {
    let variable = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let engine = Engines::default().engine(&Place::Unix(variable("HAMN_ENGINE_TEST_SOCKET"))).unwrap();
    let label = format!("{LABEL}={}", std::process::id());
    let live = std::sync::Arc::new(Live { engine, image: variable("HAMN_ENGINE_TEST_IMAGE"), label });
    // Side by side, since they share nothing; joined, so that all have ended
    // before anything is removed.
    let run = |test: Pin<Box<dyn Future<Output = ()> + Send>>| tokio::spawn(test);
    let tests = [
        ("attach", run(Box::pin(attach(live.clone())))),
        ("ends", run(Box::pin(ends(live.clone())))),
        ("limits", run(Box::pin(limits(live.clone())))),
        ("networks", run(Box::pin(networks(live.clone())))),
        ("files", run(Box::pin(files(live.clone())))),
        ("tags", run(Box::pin(tags(live.clone())))),
        ("absent", run(Box::pin(absent(live.clone())))),
        ("drop", run(Box::pin(a_dropped_wait(live.clone())))),
    ];
    let mut failed = Vec::new();
    for (name, test) in tests {
        match test.await {
            Ok(()) => println!("{name}: ok"),
            Err(error) => failed.push(format!("{name}: {error}")),
        }
    }
    live.clear().await;
    assert!(live.engine.containers(&live.label).await.unwrap().is_empty());
    assert!(failed.is_empty(), "{failed:#?}");
}

async fn attach(live: std::sync::Arc<Live>) {
    let engine = &live.engine;
    let described = engine.describe().await.unwrap();
    println!("engine {} {:?}", described.version.version, described.info.architecture);

    // More than Docker puts into one frame, in both directions.
    let id = live.make("echo", "echo early; echo why >&2; cat; echo late").await;
    let mut attached = engine.attach(&id, true).await.unwrap();
    engine.start(&id).await.unwrap();
    engine.start(&id).await.unwrap();
    let sent: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
    let (mut output, bytes) = (Vec::new(), sent.clone());
    let write = async {
        attached.input.write_all(&bytes).await.unwrap();
        attached.input.shutdown().await.unwrap();
    };
    let (_, read) = tokio::join!(write, attached.output.read_to_end(&mut output));
    read.unwrap();
    assert!(output == [b"early\n", &sent[..], b"late\n"].concat(), "{} bytes", output.len());
    assert_eq!(attached.errors.borrow().as_str(), "why\n");

    let id = live.make("both", "echo one; sleep 0.3; echo two >&2").await;
    let mut attached = engine.attach(&id, false).await.unwrap();
    engine.start(&id).await.unwrap();
    let mut output = String::new();
    attached.output.read_to_string(&mut output).await.unwrap();
    assert_eq!((output.as_str(), attached.errors.borrow().as_str()), ("one\ntwo\n", ""));
}

/// `wait` before and after the end, and `stop` with and without its grace.
async fn ends(live: std::sync::Arc<Live>) {
    let engine = &live.engine;
    let id = live.make("end", "sleep 5; exit 7").await;
    let before = engine.container(&id).await.unwrap().unwrap();
    assert!(!before.running && before.exit_code == 0 && before.name == live.name("end"));
    engine.start(&id).await.unwrap();
    assert!(engine.container(&live.name("end")).await.unwrap().unwrap().running);
    // The head of the answer comes at once, so the limit for it ends no wait.
    let limit = Duration::from_secs(2);
    let mut short = engine.clone();
    short.docker = short.docker.with_timeout(limit);
    let begin = Instant::now();
    short.wait(&id).await.unwrap();
    assert!(begin.elapsed() > limit, "{:?}", begin.elapsed());
    engine.wait(&id).await.unwrap();
    let after = engine.container(&id).await.unwrap().unwrap();
    assert!(!after.running && after.exit_code == 7 && !after.out_of_memory);
    engine.stop(&id, Duration::ZERO).await.unwrap();

    for (what, script, grace, code, seconds) in [
        ("obeys", "trap 'exit 5' TERM; while :; do sleep 0.1; done", 10, 5, 0..5),
        ("ignores", "trap '' TERM; while :; do sleep 0.1; done", 1, 137, 1..6),
        ("killed", "trap '' TERM; while :; do sleep 0.1; done", 0, 137, 0..5),
    ] {
        let id = live.make(what, script).await;
        engine.start(&id).await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let begin = Instant::now();
        engine.stop(&id, Duration::from_secs(grace)).await.unwrap();
        assert!(seconds.contains(&begin.elapsed().as_secs()), "{what}: {:?}", begin.elapsed());
        let end = engine.container(&id).await.unwrap().unwrap();
        assert!(!end.running && end.exit_code == code, "{what}: {end:?}");
        assert_eq!(engine.used_bytes(&id).await, Ok(None), "{what}");
    }
}

async fn limits(live: std::sync::Arc<Live>) {
    let engine = &live.engine;
    let mut body = live.body("sleep 60");
    let host = body.host_config.as_mut().unwrap();
    host.restart_policy = Some(RestartPolicy { name: Some(RestartPolicyNameEnum::ALWAYS), ..Default::default() });
    let (id, warnings) = engine.create(&live.name("limits"), body).await.unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let made = engine.container(&id).await.unwrap().unwrap();
    assert!(made.restarts && made.limits.memory == 64 * MIB && made.limits.nano_cpus == 0);
    // Upwards, where the memory alone is refused.
    let limits = Limits { memory: 128 * MIB, memory_swap: 128 * MIB, nano_cpus: Some(500_000_000) };
    engine.update(&id, &limits).await.unwrap();
    let updated = engine.container(&id).await.unwrap().unwrap();
    assert!(!updated.restarts && limits.memory_is_kept(&updated.limits));
    assert_eq!((updated.limits.memory_swap, updated.limits.nano_cpus), (128 * MIB, 500_000_000));
    engine.start(&id).await.unwrap();
    let used = engine.used_bytes(&id).await.unwrap().unwrap();
    assert!((1..64 << 20).contains(&used), "{used}");
    let fault = engine.create(&live.name("limits"), live.body("true")).await.unwrap_err();
    assert!(matches!(fault, Fault::Refused { status: 409, .. }), "{fault:?}");
    engine.stop(&id, Duration::ZERO).await.unwrap();
}

async fn networks(live: std::sync::Arc<Live>) {
    let engine = &live.engine;
    let range = bollard::models::IpamConfig { subnet: Some("10.213.77.16/28".into()), ..Default::default() };
    let body = |name: String| NetworkCreateRequest {
        name,
        labels: Some(live.labels()),
        enable_ipv6: Some(false),
        ipam: Some(Ipam { config: Some(vec![range.clone()]), ..Default::default() }),
        ..Default::default()
    };
    let id = engine.create_network(body(live.name("network"))).await.unwrap();
    let found = engine.network(&id).await.unwrap().unwrap();
    assert!(found.name == live.name("network") && !found.ipv6 && found.subnets == ["10.213.77.16/28"]);
    assert_eq!(engine.networks(Some(&live.label)).await.unwrap()[0].id, id);
    assert!(engine.networks(None).await.unwrap().len() > 1);
    let fault = engine.create_network(body(live.name("other"))).await.unwrap_err();
    assert!(matches!(&fault, Fault::Refused { message, .. } if message.contains("overlaps")), "{fault:?}");

    let mut body = live.body("sleep 60");
    body.host_config.as_mut().unwrap().network_mode = Some(live.name("network"));
    let (container, _) = engine.create(&live.name("connected"), body).await.unwrap();
    let ours = |container: &Container| container.networks.get(&live.name("network")).cloned();
    let made = engine.container(&container).await.unwrap().unwrap();
    assert_eq!(ours(&made), Some((String::new(), Vec::new())), "the engine knows the ID before the first start");
    engine.start(&container).await.unwrap();
    let on = engine.container(&container).await.unwrap().unwrap();
    assert_eq!(ours(&on).unwrap().0, id);
    let fault = engine.remove_network(&id).await.unwrap_err();
    assert!(matches!(fault, Fault::Refused { .. }), "{fault:?}");
    let leave = bollard::models::NetworkDisconnectRequest { container: container.clone(), force: Some(true) };
    engine.docker.disconnect_network(&id, leave).await.unwrap();
    let address = Ipv4Addr::new(169, 254, 100, 1);
    engine.connect(&id, &container, &[address]).await.unwrap();
    let on = engine.container(&container).await.unwrap().unwrap();
    assert_eq!(ours(&on), Some((id.clone(), vec![address])));
    engine.remove(&container).await.unwrap();
    engine.remove_network(&id).await.unwrap();
}

/// A volume that is there keeps its labels; a tar goes in with its owners.
async fn files(live: std::sync::Arc<Live>) {
    let engine = &live.engine;
    let name = live.name("volume");
    let first = engine.create_volume(&name, live.labels()).await.unwrap();
    assert_eq!(first, live.labels());
    let again = engine.create_volume(&name, HashMap::from([("other".into(), "1".into())])).await.unwrap();
    assert_eq!(again, first);
    assert_eq!(engine.volume(&name).await.unwrap(), Some(first));

    let mut body = live.body("true");
    body.host_config.as_mut().unwrap().mounts = Some(vec![bollard::models::Mount {
        target: Some("/data".into()),
        source: Some(name.clone()),
        typ: Some(bollard::models::MountType::VOLUME),
        ..Default::default()
    }]);
    body.volumes = Some(vec!["/nameless".into()]);
    let (id, _) = engine.create(&live.name("files"), body).await.unwrap();
    let volumes = engine.container(&id).await.unwrap().unwrap().volumes;
    assert!(volumes.contains(&(name.clone(), "/data".into())) && volumes.len() == 2, "{volumes:?}");
    let nameless = volumes.iter().find(|(_, path)| path == "/nameless").unwrap().0.clone();
    assert!(engine.volume(&nameless).await.unwrap().is_some());
    assert!(matches!(engine.remove_volume(&name).await, Err(Fault::Refused { status: 409, .. })));

    let mut tar = tar::Builder::new(Vec::new());
    let mut head = tar::Header::new_gnu();
    head.set_uid(1234);
    head.set_gid(567);
    head.set_mode(0o640);
    head.set_size(3);
    tar.append_data(&mut head, "file", &b"abc"[..]).unwrap();
    let mut head = tar::Header::new_gnu();
    head.set_entry_type(tar::EntryType::Symlink);
    head.set_size(0);
    head.set_mode(0o777);
    tar.append_link(&mut head, "one", "two").unwrap();
    tar.append_link(&mut head, "two", "/data/file").unwrap();
    engine.put_archive(&id, "/data", tar.into_inner().unwrap(), false).await.unwrap();
    assert_eq!(engine.link_target(&id, "/data/one").await.unwrap().as_deref(), Some("/data/file"));
    assert_eq!(engine.link_target(&id, "/data/file").await.unwrap(), None);
    assert!(matches!(engine.link_target(&id, "/data/none").await, Err(Fault::Missing(_))));
    let all = engine.archive(&id, "/data/file", 1 << 20).await.unwrap();
    let head = tar::Header::from_byte_slice(&all[..512]);
    assert_eq!((head.uid().unwrap(), head.gid().unwrap(), head.size().unwrap()), (1234, 567, 3));
    assert_eq!(engine.archive(&id, "/", 512).await.unwrap().len(), 512);

    engine.remove(&id).await.unwrap();
    assert_eq!(engine.volume(&nameless).await.unwrap(), None);
    engine.remove_volume(&name).await.unwrap();
}

async fn tags(live: std::sync::Arc<Live>) {
    let engine = &live.engine;
    let image = engine.image(&live.image).await.unwrap().unwrap();
    assert!(image.id.starts_with("sha256:") && ["arm64", "amd64"].contains(&image.architecture.as_str()), "{image:?}");
    let tag = live.name("tag:1");
    engine.tag(&image.id, &tag).await.unwrap();
    engine.tag(&image.id, &tag).await.unwrap();
    assert_eq!(engine.image(&tag).await.unwrap().unwrap().id, image.id);
    engine.untag(&tag).await.unwrap();
    engine.untag(&tag).await.unwrap();
    assert!(engine.image(&tag).await.unwrap().is_none());
    assert_eq!(engine.image(&image.id).await.unwrap().unwrap().id, image.id);
    assert!(!image.is_empty_of_hamn, "{image:?}");

    // The empty image that takes a tag away is known by what is in it.
    engine.tag(&image.id, &tag).await.unwrap();
    engine.displace(&tag).await.unwrap();
    let empty = engine.image(&tag).await.unwrap().unwrap();
    assert!(empty.is_empty_of_hamn, "{empty:?}");
    assert_eq!(engine.drop_tag(&tag, |_| false).await.unwrap(), None);
    assert!(engine.image(&empty.id).await.unwrap().is_none());

    // An image with no other tag, and a container of it that is off.
    let source = live.make("source", "true").await;
    let (repository, version) = tag.rsplit_once(':').unwrap();
    let options = bollard::query_parameters::CommitContainerOptions {
        container: Some(source),
        repo: Some(repository.into()),
        tag: Some(version.into()),
        ..Default::default()
    };
    engine.docker.commit_container(options, bollard::models::ContainerConfig::default()).await.unwrap();
    let own = engine.image(&tag).await.unwrap().unwrap();
    let mut body = live.body("true");
    body.image = Some(own.id.clone());
    let (user, _) = engine.create(&live.name("user"), body).await.unwrap();
    let fault = engine.untag(&tag).await.unwrap_err();
    println!("untag of the only name of an image in use: {fault:?}");
    assert!(matches!(fault, Fault::Refused { status: 409, .. }));
    assert_eq!(engine.container(&user).await.unwrap().unwrap().image_id, own.id);
    engine.remove(&user).await.unwrap();
    engine.untag(&tag).await.unwrap();
    assert!(engine.image(&own.id).await.unwrap().is_none());
}

async fn absent(live: std::sync::Arc<Live>) {
    let (engine, name) = (&live.engine, live.name("absent"));
    assert!(engine.container(&name).await.unwrap().is_none());
    assert!(engine.network(&name).await.unwrap().is_none());
    assert!(engine.volume(&name).await.unwrap().is_none());
    assert!(engine.image(&name).await.unwrap().is_none());
    assert_eq!(engine.used_bytes(&name).await, Ok(None));
    engine.stop(&name, Duration::ZERO).await.unwrap();
    engine.remove(&name).await.unwrap();
    engine.remove_network(&name).await.unwrap();
    engine.remove_volume(&name).await.unwrap();
    for fault in [engine.start(&name).await, engine.wait(&name).await, engine.attach(&name, true).await.map(drop)] {
        assert!(matches!(fault, Err(Fault::Missing(_))), "{fault:?}");
    }
    let mut body = live.body("true");
    body.image = Some(live.name("no-such-image"));
    assert!(matches!(engine.create(&name, body).await, Err(Fault::Missing(_))));
    let nowhere = Engines::default().engine(&Place::Unix("/nowhere/docker.sock".into())).unwrap();
    assert!(matches!(nowhere.describe().await, Err(Fault::Unreached(_))));
}

/// A wait that nobody listens to must not hold the container.
async fn a_dropped_wait(live: std::sync::Arc<Live>) {
    let engine = &live.engine;
    let id = live.make("dropped", "sleep 60").await;
    engine.start(&id).await.unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(300), engine.wait(&id)).await.is_err());
    engine.remove(&id).await.unwrap();
    assert!(engine.container(&id).await.unwrap().is_none());
}
