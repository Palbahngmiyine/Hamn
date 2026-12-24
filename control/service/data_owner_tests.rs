use super::*;
use crate::service::{
    engine::Reach,
    fake_engine::{FakeEngine, How, Image, Node, When},
    transport::small::serve,
};
use base64::prelude::{BASE64_STANDARD, Engine as _};
use bollard::models::{ContainerCreateBody, HostConfig, Mount, MountType, MountVolumeOptions};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::io::AsyncWriteExt;

const NOBODY: Option<Owner> = Some((0, 0));

/// Owner, time and emptiness, without what the product makes of them.
pub async fn seen(engine: &Engine, container: &str, path: &str) -> (Owner, u64, bool) {
    let tar = engine.archive(container, path, 1 << 20).await.unwrap();
    let head = tar::Header::from_byte_slice(&tar[..512]);
    ((head.uid().unwrap(), head.gid().unwrap()), head.mtime().unwrap(), tar[512..1024].iter().all(|byte| *byte == 0))
}
fn passwd() -> Vec<(String, Node)> {
    vec![
        ("/etc/passwd".into(), Node::File("root:x:0:0::/:\ntoor:x:0:0::/:\napp:x:4444:4445::/:\n".into())),
        ("/etc/group".into(), Node::File("root:x:0:\nother:x:77:\n".into())),
    ]
}

/// A container `web` with the new volume `data` at `mount`.
struct Bench {
    fake: FakeEngine,
    engine: Engine,
    mount: &'static str,
    user: &'static str,
}
impl Bench {
    async fn new(mount: &'static str, user: &'static str, files: &[(&str, Node)]) -> Self {
        Self::on(FakeEngine::start().await, mount, user, files).await
    }
    async fn on(fake: FakeEngine, mount: &'static str, user: &'static str, files: &[(&str, Node)]) -> Self {
        let engine = Engine::new(Reach::Tcp(fake.address())).unwrap();
        let mut all = passwd();
        all.extend(files.iter().map(|(path, node)| ((*path).to_owned(), node.clone())));
        fake.image("app", Image { user: user.into(), files: all, ..Default::default() });
        let bench = Self { fake, engine, mount, user };
        bench.make().await;
        bench
    }
    async fn make(&self) {
        let volume = Mount {
            typ: Some(MountType::VOLUME),
            source: Some("data".into()),
            target: Some(self.mount.into()),
            volume_options: Some(MountVolumeOptions { no_copy: Some(true), ..Default::default() }),
            ..Default::default()
        };
        let body = ContainerCreateBody {
            image: Some("app".into()),
            host_config: Some(HostConfig { mounts: Some(vec![volume]), ..Default::default() }),
            ..Default::default()
        };
        self.engine.create("web", body).await.unwrap();
    }
    async fn settle(&self) -> Result<()> {
        settle(&self.engine, "web", self.mount, self.user, NOBODY).await
    }
    async fn owner(&self, path: &str) -> Owner {
        seen(&self.engine, "web", path).await.0
    }
    fn changes(&self) -> usize {
        self.fake.requests().iter().filter(|request| request.starts_with("PUT")).count()
    }
}

#[tokio::test]
async fn usual() {
    // The folder of the image has an owner and a file, and neither counts.
    let files = [("/data", Node::Folder(5, 6)), ("/data/file", Node::File("text".into()))];
    for (user, owner) in [("app", (4444, 4445)), ("app:other", (4444, 77)), ("5555", (5555, 0)), ("toor", (0, 0))] {
        let bench = Bench::new("/data", user, &files).await;
        assert_eq!(seen(&bench.engine, "web", "/data").await.0, (0, 0));
        bench.settle().await.unwrap();
        assert_eq!(bench.owner("/data").await, owner, "{user}");
    }
    let bench = Bench::new("/data", "", &files).await;
    bench.settle().await.unwrap();
    assert_eq!((bench.owner("/data").await, bench.changes()), ((0, 0), 0));
}

#[tokio::test]
async fn absent() {
    let bench = Bench::new("/srv/app/data", "app", &[]).await;
    bench.settle().await.unwrap();
    assert_eq!(bench.owner("/srv/app/data").await, (4444, 4445));
    assert_eq!(bench.owner("/srv/app").await, (0, 0));
}

#[tokio::test]
async fn linked_parent() {
    let bench =
        Bench::new("/link/db", "app", &[("/srv/db", Node::Folder(0, 0)), ("/link", Node::Link("srv".into()))]).await;
    bench.settle().await.unwrap();
    assert_eq!(bench.owner("/srv/db").await, (4444, 4445));
    assert_eq!(bench.engine.link_target("web", "/link").await.unwrap().as_deref(), Some("/srv"));
}

/// The engine answers 200 at the link too, and puts a folder in its place.
#[tokio::test]
async fn linked_folder() {
    let files =
        [("/srv/db", Node::Folder(0, 0)), ("/one", Node::Link("two".into())), ("/two", Node::Link("/srv/db".into()))];
    let bench = Bench::new("/one", "app", &files).await;
    bench.settle().await.unwrap();
    assert_eq!(bench.owner("/srv/db").await, (4444, 4445));
    for link in ["/one", "/two"] {
        assert_eq!(bench.engine.link_target("web", link).await.unwrap().as_deref(), Some("/srv/db"));
    }
}

/// Data is there, or another user has the folder: a service that runs may be
/// using it.
#[tokio::test]
async fn a_volume_in_use_stays_as_it_is() {
    let bench = Bench::new("/data", "root", &[]).await;
    bench.engine.start("web").await.unwrap();
    assert!(!seen(&bench.engine, "web", "/data").await.2, "it has written nothing");
    let other = |user| settle(&bench.engine, "web", "/data", user, NOBODY);
    other("app").await.unwrap();
    assert_eq!((bench.owner("/data").await, bench.changes()), ((0, 0), 0));

    let bench = Bench::new("/data", "app", &[]).await;
    bench.settle().await.unwrap();
    settle(&bench.engine, "web", "/data", "5555", NOBODY).await.unwrap();
    assert_eq!((bench.owner("/data").await, bench.changes()), ((4444, 4445), 1));
}

#[tokio::test]
async fn a_user_that_the_image_does_not_know_is_told() {
    let bench = Bench::new("/data", "nobody-here", &[]).await;
    let failure = bench.settle().await.unwrap_err();
    assert_eq!(failure.code, "operationFailed");
    assert!(failure.message.contains("nobody-here"), "{}", failure.message);
    assert_eq!(bench.owner("/data").await, (0, 0));
}

/// Also when the user is root, whose folder looks the same before and after.
#[tokio::test]
async fn an_answer_without_a_change_is_no_success() {
    for user in ["app", "toor"] {
        let bench = Bench::new("/data", user, &[]).await;
        bench.fake.fail("PUT", 1, When::Before, How::Answer(Vec::new()));
        assert_eq!(bench.settle().await.unwrap_err().code, "operationFailed", "{user}");
        bench.settle().await.unwrap();
    }
}

/// Whatever is lost on the way, the next call ends it. With `userns-remap` the
/// folder belongs to nobody between the two changes.
#[tokio::test]
async fn again() {
    for (first, owner) in [(0, (4444, 77)), (100_000, (104_444, 100_077))] {
        let new = async || {
            let fake = FakeEngine::start().await;
            fake.remap(first);
            Bench::on(fake, "/data", "app:other", &[]).await
        };
        let settle =
            async |bench: &Bench| settle(&bench.engine, "web", "/data", bench.user, Some((first, first))).await;
        let bench = new().await;
        let made = bench.fake.requests().len();
        settle(&bench).await.unwrap();
        assert_eq!(bench.owner("/data").await, owner);
        let count = bench.fake.requests().len() - made - 1;
        assert!(count >= if first == 0 { 4 } else { 6 }, "{count}");
        for nth in 1..=count {
            for (when, how) in
                [(When::Before, How::Drop), (When::After, How::Drop), (When::Before, How::Status(500, "no"))]
            {
                let shown = format!("{first}, request {nth}, {when:?} {how:?}");
                let bench = new().await;
                bench.fake.fail("", nth, when, how);
                settle(&bench).await.expect_err(&shown);
                // The container of the first try is removed, the volume stays.
                bench.engine.remove("web").await.unwrap();
                bench.make().await;
                settle(&bench).await.unwrap_or_else(|failure| panic!("{shown}: {}", failure.message));
                assert_eq!(bench.owner("/data").await, owner, "{shown}");
            }
        }
    }
}

#[tokio::test]
async fn an_engine_that_maps_users_gets_numbers() {
    let new = async |user| {
        let fake = FakeEngine::start().await;
        fake.remap(100_000);
        Bench::on(fake, "/data", user, &[]).await
    };
    let root = Some((100_000, 100_000));
    for (user, owner) in [("app", (104_444, 104_445)), ("5555", (105_555, 100_000)), ("toor", (100_000, 100_000))] {
        let bench = new(user).await;
        assert_eq!(bench.owner("/data").await, (100_000, 100_000));
        settle(&bench.engine, "web", "/data", user, root).await.unwrap();
        assert_eq!(bench.owner("/data").await, owner, "{user}");
        settle(&bench.engine, "web", "/data", user, root).await.unwrap();
        assert_eq!(bench.owner("/data").await, owner, "{user}");
    }
    // More users than the engine has for a container. It stays refused, also
    // when the number of the user is one that the engine has for another.
    for user in ["70000", "4444:150000", "150000:150000"] {
        let bench = new(user).await;
        for _ in 0..2 {
            let failure = settle(&bench.engine, "web", "/data", user, root).await.expect_err(user);
            assert!(failure.message.contains("cannot be mapped"), "{}", failure.message);
        }
    }

    let bench = new("app").await;
    let failure = settle(&bench.engine, "web", "/data", "app", None).await.unwrap_err();
    assert_eq!((failure.code.as_str(), bench.changes()), ("unsupportedOperation", 0));
    settle(&bench.engine, "web", "/data", "", None).await.unwrap();
}

/// An owner that no container can be shuts out its root too. The image that
/// comes after it may have no user, and then nothing else would be done.
#[tokio::test]
async fn a_root_after_a_refused_user_can_write() {
    for user in ["70000", "150000:150000"] {
        let fake = FakeEngine::start().await;
        fake.remap(100_000);
        let mut bench = Bench::on(fake, "/data", user, &[]).await;
        let root = Some((100_000, 100_000));
        settle(&bench.engine, "web", "/data", user, root).await.unwrap_err();
        bench.engine.remove("web").await.unwrap();
        bench.fake.image("app", Image::default());
        bench.user = "";
        bench.make().await;
        settle(&bench.engine, "web", "/data", bench.user, root).await.unwrap();
        assert_eq!(bench.owner("/data").await, (100_000, 100_000), "{user}");
    }
}

#[tokio::test]
async fn links_have_an_end() {
    let looks = Arc::new(AtomicUsize::new(0));
    let seen = looks.clone();
    let reach = serve(move |_, mut stream| {
        seen.fetch_add(1, Ordering::Relaxed);
        let link =
            json!({"name": "a", "size": 1, "mode": 0x0800_01ff, "mtime": "2026-01-01T00:00:00Z", "linkTarget": "/a"});
        let link = BASE64_STANDARD.encode(link.to_string());
        let head = format!("HTTP/1.1 200 OK\r\nX-Docker-Container-Path-Stat: {link}\r\nContent-Length: 0\r\n\r\n");
        async move { stream.write_all(head.as_bytes()).await.unwrap() }
    })
    .await;
    let failure = settle(&Engine::new(reach).unwrap(), "web", "/data", "app", NOBODY).await.unwrap_err();
    assert!(failure.message.contains("more than 40 links"), "{}", failure.message);
    assert_eq!(looks.load(Ordering::Relaxed), 41);
}

/// What an engine sends is read as far as it can be, and a folder is empty only
/// when nothing says otherwise.
#[test]
fn only_a_whole_archive_shows_an_empty_folder() {
    let (_, one) = entry("/data", (7, 8), DONE).unwrap();
    let read = |tar: &[u8]| folder(tar).map(|folder| (folder.owner, folder.is_empty));
    assert_eq!(read(&one), Some(((7, 8), true)));
    let head = &one[..512];
    let second = |bytes: &[u8]| [head, bytes].concat();
    assert_eq!(read(&second(&one)), Some(((7, 8), false)));
    assert_eq!(read(&second(&one[..100])), Some(((7, 8), false)));
    assert_eq!(read(&second(&[b'x'; 512])), Some(((7, 8), false)));
    // As long as what is read at most: the rest was cut.
    assert_eq!(read(&second(&vec![0; HEAD_MAX - 512])), Some(((7, 8), false)));
    for bad in [&[][..], &one[..511], &[0; 1024], &[b'x'; 1024]] {
        assert_eq!(read(bad), None);
    }
    let mut file = tar::Header::new_gnu();
    file.set_size(0);
    file.set_cksum();
    assert_eq!(read(file.as_bytes()), None);
}

#[test]
fn an_entry_goes_to_the_parent() {
    let long = "n".repeat(255);
    let deep = format!("/a/{long}");
    for (path, parent, name) in [
        ("/data", "/", "data/"),
        ("/a/b c/ä", "/a/b c", "ä/"),
        ("/a/b/", "/a", "b/"),
        (&deep, "/a", &format!("{long}/")),
    ] {
        let (to, tar) = entry(path, (1, 2_000_000_000), DONE).unwrap();
        assert_eq!(to, parent);
        let mut archive = tar::Archive::new(tar.as_slice());
        let entries: Vec<_> = archive.entries().unwrap().map(|entry| entry.unwrap()).collect();
        assert_eq!(entries.len(), 1);
        let head = entries[0].header();
        assert_eq!(entries[0].path().unwrap().to_str(), Some(name));
        assert_eq!((head.uid().unwrap(), head.gid().unwrap(), head.mode().unwrap()), (1, 2_000_000_000, 0o755));
        assert!(head.entry_type().is_dir());
    }
    for bad in ["/", "", "data"] {
        assert!(entry(bad, (0, 0), DONE).is_none(), "{bad}");
    }
}
