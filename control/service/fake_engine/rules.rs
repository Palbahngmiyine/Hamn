//! What a Docker Engine does, asked of the fake one by `cargo test`, and of a
//! real one by hand with the same assertions:
//!
//! ```text
//! HAMN_HELPER_TEST_ENGINE=/var/run/docker.sock HAMN_HELPER_TEST_PROGRAM=.../hamn-helper \
//! HAMN_ENGINE_TEST_IMAGE=<an image there with busybox> cargo test -- --ignored real_engine
//! ```
//!
//! Only on an engine for tests, on the computer where the test runs. Everything
//! made there has a name with `hamn-rules` and is removed, also after a failure.
use super::{helper::frame, http, *};
use futures_util::future::{LocalBoxFuture, join_all};
use std::{collections::BTreeSet, io::Read, path::PathBuf, time::Instant};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf},
    task::{JoinSet, LocalSet},
};

macro_rules! rules {
    ($($name:ident)*) => {
        /// The same names as those of the rules.
        mod fake {
            $(#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
            async fn $name() {
                super::$name(super::On::fake(stringify!($name)).await).await
            })*
        }
        const RULES: &[(&str, fn(On) -> LocalBoxFuture<'static, ()>)] =
            &[$((stringify!($name), |on| Box::pin($name(on)))),*];
    };
}
rules! {
    a_container_starts_and_stops_and_starts_again
    a_container_that_is_not_there_is_404
    creation_is_refused_for_what_the_engine_lacks
    a_term_is_obeyed_or_followed_by_a_kill
    an_end_has_a_code_that_every_wait_tells
    memory_beyond_the_limit_is_told
    an_attachment_gets_all_from_the_first_byte
    an_unread_attachment_keeps_a_container
    standard_input_ends_with_its_client
    a_container_can_remove_itself
    removal_takes_anonymous_volumes_only
    a_change_goes_on_without_its_client
    limits_change_together
    names_move
    lists_are_filtered
    networks_do_not_overlap
    a_network_is_kept_by_what_runs
    a_container_finds_its_network_at_its_start
    a_network_namespace_is_shared
    volumes_stay_as_they_were_made
    archives_follow_links
    archives_change_owners
    archives_give_to_the_user
    a_user_has_to_exist
    images_have_names
    the_inner_helper_reaches_the_service
    the_inner_helper_ends_at_a_breach
    the_outer_helper_brings_connections
    helpers_that_answer_once
    an_old_client_is_refused
    the_answers_have_the_same_members
}

#[tokio::test]
#[ignore = "run with a Docker Engine for tests by hand: it makes and removes containers, networks, volumes and images"]
async fn real_engine() {
    let setting = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
    let on = On {
        to: To::Socket(setting("HAMN_HELPER_TEST_ENGINE").into()),
        fake: None,
        rule: "all",
        image: setting("HAMN_ENGINE_TEST_IMAGE"),
        program: std::fs::read(setting("HAMN_HELPER_TEST_PROGRAM")).unwrap().into(),
    };
    on.clean("hamn-rules").await;
    let only = std::env::var("HAMN_ENGINE_TEST_RULE").unwrap_or_default();
    let (local, mut running) = (LocalSet::new(), JoinSet::new());
    for (name, rule) in RULES.iter().filter(|rule| rule.0.contains(&only)) {
        let on = On { rule: name, ..on.clone() };
        running.spawn_local_on(
            async move {
                let passed = tokio::task::spawn_local(rule(on.clone())).await.is_ok();
                on.clean(&on.name("")).await;
                (*name, passed)
            },
            &local,
        );
    }
    let (mut passed, mut failed) = (0, Vec::new());
    let results = async {
        while let Some(rule) = running.join_next().await {
            match rule.unwrap() {
                (_, true) => passed += 1,
                (name, false) => failed.push(name),
            }
        }
    };
    local.run_until(results).await;
    on.clean("hamn-rules").await;
    println!("{passed} rules hold");
    assert!(failed.is_empty() && passed > 0, "{failed:?}");
}

// ---- asking ----

#[derive(Clone)]
#[cfg_attr(not(unix), allow(dead_code))]
enum To {
    Tcp(SocketAddr),
    Socket(PathBuf),
}
trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// The engine that a rule is asked of.
#[derive(Clone)]
struct On {
    to: To,
    fake: Option<Arc<FakeEngine>>,
    rule: &'static str,
    /// Has a shell, on a real engine.
    image: String,
    /// The connection helper.
    program: Arc<[u8]>,
}
/// The port of every service and target here.
const PORT: u16 = 5432;
const LONG: Duration = Duration::from_secs(60);

impl On {
    async fn fake(rule: &'static str) -> Self {
        let fake = FakeEngine::start().await;
        On {
            to: To::Tcp(fake.address()),
            fake: Some(Arc::new(fake)),
            rule,
            image: "app".into(),
            program: Arc::from(*b"program"),
        }
    }
    /// What this rule calls something.
    fn name(&self, what: &str) -> String {
        format!("hamn-rules-{}-{what}", self.rule.replace('_', "-"))
    }
    /// A range that no other rule has.
    fn range(&self, part: u32) -> String {
        let at = RULES.iter().position(|(name, _)| *name == self.rule).unwrap();
        format!("10.201.{at}.{}/28", part * 16)
    }
    async fn open(&self) -> Box<dyn Stream> {
        match &self.to {
            // With a small buffer, so that a client that does not read is noticed
            // after little on each system: Windows lets it grow to many MiB.
            To::Tcp(address) => {
                let socket = TcpSocket::new_v4().unwrap();
                socket.set_recv_buffer_size(64 << 10).unwrap();
                Box::new(socket.connect(*address).await.unwrap())
            }
            #[cfg(unix)]
            To::Socket(path) => Box::new(tokio::net::UnixStream::connect(path).await.unwrap()),
            #[cfg(not(unix))]
            To::Socket(_) => unimplemented!("a real engine here"),
        }
    }
    async fn sent(
        &self,
        method: &str,
        path: &str,
        kind: &str,
        body: &[u8],
    ) -> (http::Message, BufReader<Box<dyn Stream>>) {
        let mut stream = BufReader::new(self.open().await);
        let path = if path.starts_with("/v") { path.to_owned() } else { format!("/v1.44{path}") };
        let headers =
            [("Host", "engine".into()), ("Content-Type", kind.into()), ("Content-Length", body.len().to_string())];
        let mut headers = headers.to_vec();
        match path.contains("/attach") {
            true => headers.extend([("Connection", "Upgrade".into()), ("Upgrade", "tcp".into())]),
            false => headers.push(("Connection", "close".into())),
        }
        // An engine that refuses early does not read the rest.
        let _ = http::send(&mut stream, &format!("{method} {path} HTTP/1.1"), &headers, body).await;
        let message = tokio::time::timeout(LONG, http::head(&mut stream)).await;
        let message = message.unwrap_or_else(|_| panic!("{method} {path}: no answer")).unwrap().expect("an answer");
        (message, stream)
    }
    async fn raw(&self, method: &str, path: &str, kind: &str, body: &[u8]) -> (u16, http::Message) {
        let (mut message, mut stream) = self.sent(method, path, kind, body).await;
        let status = status(&message);
        if method != "HEAD" && ![204, 304].contains(&status) {
            let body = http::body(&mut stream, &mut message, http::Body::ToTheEnd);
            tokio::time::timeout(LONG, body).await.unwrap_or_else(|_| panic!("{method} {path}: no end")).unwrap();
        }
        (status, message)
    }
    async fn ask(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = if body.is_null() { Vec::new() } else { body.to_string().into_bytes() };
        let (status, message) = self.raw(method, path, "application/json", &body).await;
        (status, serde_json::from_slice(&message.body).unwrap_or(Value::Null))
    }
    async fn get(&self, path: &str) -> (u16, Value) {
        self.ask("GET", path, Value::Null).await
    }
    async fn post(&self, path: &str) -> (u16, Value) {
        self.ask("POST", path, Value::Null).await
    }
    async fn delete(&self, path: &str) -> (u16, Value) {
        self.ask("DELETE", path, Value::Null).await
    }
    async fn inspect(&self, name: &str) -> Value {
        let (status, value) = self.get(&format!("/containers/{name}/json")).await;
        assert_eq!(status, 200, "{name}: {value}");
        value
    }

    // ---- making ----

    /// Creates a container whose config is that of a service with `app`,
    /// changed by `more`. Its ID.
    async fn service(&self, name: &str, app: &App, more: Value) -> String {
        let (status, answer) = self.create(name, app, more).await;
        assert_eq!(status, 201, "{answer}");
        answer["Id"].as_str().unwrap().to_owned()
    }
    async fn create(&self, name: &str, app: &App, more: Value) -> (u16, Value) {
        let mut config = json!({"Image": self.image, "Labels": {"hamn-rules": self.rule}, "HostConfig": {}});
        merge(&mut config, more);
        match &self.fake {
            Some(fake) => {
                // One image for each app, since a container may start later.
                if config["Image"] == self.image {
                    fake.image(name, Image { app: app.clone(), ..Default::default() });
                    config["Image"] = name.into();
                }
            }
            None if config["Image"] == self.image => {
                config["Entrypoint"] = json!(["sh", "-c", script(app, &config)]);
            }
            None => {}
        }
        self.ask("POST", &format!("/containers/create?name={name}"), config).await
    }
    async fn started(&self, name: &str, app: &App, more: Value) -> String {
        let id = self.service(name, app, more).await;
        self.start(name).await;
        id
    }
    async fn start(&self, name: &str) {
        let (status, answer) = self.post(&format!("/containers/{name}/start")).await;
        assert_eq!(status, 204, "{name}: {answer}");
    }
    async fn network(&self, name: &str, range: &str) -> String {
        let body = json!({"Name": name, "Labels": {"hamn-rules": self.rule}, "IPAM": {"Config": [{"Subnet": range}]}});
        let (status, answer) = self.ask("POST", "/networks/create", body).await;
        assert_eq!(status, 201, "{answer}");
        answer["Id"].as_str().unwrap().to_owned()
    }
    /// Loads the helper, and gives its ID.
    async fn helper(&self) -> String {
        let name = self.name("helper");
        let (id, tar) = layout(&name, &self.program);
        let (status, message) = self.raw("POST", "/images/load?quiet=1", "application/x-tar", &tar).await;
        let said = String::from_utf8_lossy(&message.body).into_owned();
        assert!(status == 200 && said.contains(&format!("Loaded image: {name}:1")), "{status} {said}");
        id
    }
    /// An image with these files and no program that starts.
    async fn files(&self, name: &str, user: &str, volumes: &[&str], files: &[(&str, Node)]) {
        let files: Vec<_> = files.iter().map(|(path, node)| ((*path).to_owned(), node.clone())).collect();
        if let Some(fake) = &self.fake {
            let volumes = volumes.iter().map(|path| (*path).to_owned()).collect();
            fake.image(name, Image { user: user.into(), volumes, files, ..Default::default() });
            return;
        }
        let mut path =
            format!("/images/create?fromSrc=-&repo={name}&tag=latest&changes={}", escaped("ENTRYPOINT [\"/app\"]"));
        for change in volumes
            .iter()
            .map(|path| format!("VOLUME {path}"))
            .chain((!user.is_empty()).then(|| format!("USER {user}")))
        {
            path += &format!("&changes={}", escaped(&change));
        }
        let files: Vec<_> =
            files.into_iter().map(|(path, node)| (path.trim_start_matches('/').to_owned(), node)).collect();
        let (status, message) = self.raw("POST", &path, "application/x-tar", &packed(&files, 0)).await;
        assert_eq!(status, 200, "{}", String::from_utf8_lossy(&message.body));
    }
    /// Waits for a line that the service has written into its root disk.
    async fn wrote(&self, name: &str, line: &str) {
        let path = format!("/containers/{name}/archive?path={}", escaped(&format!("/{line}")));
        eventually(line, async || self.raw("HEAD", &path, "", b"").await.0 == 200).await
    }
    async fn attach(&self, name: &str) -> Attachment {
        let path = format!("/containers/{name}/attach?stream=1&stdin=1&stdout=1&stderr=1");
        let (message, stream) = self.sent("POST", &path, "", b"").await;
        assert_eq!(status(&message), 101, "{}", message.first);
        assert_eq!(message.headers["content-type"], "application/vnd.docker.multiplexed-stream");
        let (from, to) = tokio::io::split(stream);
        Attachment { from, to: Some(to), out: Vec::new(), err: Vec::new() }
    }
    /// A helper that is attached and runs.
    async fn role(&self, name: &str, image: &str, words: &[&str], host: Value) -> Attachment {
        let config = json!({"Image": image, "Cmd": words, "OpenStdin": true, "StdinOnce": true, "AttachStdin": true, "HostConfig": host});
        self.service(name, &App::default(), config).await;
        let attachment = self.attach(name).await;
        self.start(name).await;
        attachment
    }
    async fn clean(&self, part: &str) {
        let filter = |kind: &str| format!("/{kind}?all=1&filters={}", escaped(&json!({"name": [part]}).to_string()));
        for one in self.get(&filter("containers/json")).await.1.as_array().unwrap() {
            self.delete(&format!("/containers/{}?force=1&v=1", one["Id"].as_str().unwrap())).await;
        }
        for one in self.get(&filter("networks")).await.1.as_array().unwrap() {
            self.delete(&format!("/networks/{}", one["Id"].as_str().unwrap())).await;
        }
        for one in self.get(&filter("volumes")).await.1["Volumes"].as_array().into_iter().flatten() {
            self.delete(&format!("/volumes/{}", one["Name"].as_str().unwrap())).await;
        }
        for one in self.get("/images/json").await.1.as_array().unwrap() {
            for tag in texts(&one["RepoTags"]).iter().filter(|tag| tag.starts_with(part)) {
                self.delete(&format!("/images/{tag}")).await;
            }
        }
    }
}

/// What the fake's service does, for a shell of busybox.
fn script(app: &App, config: &Value) -> String {
    let mounts = config["HostConfig"]["Mounts"].as_array().cloned().unwrap_or_default();
    let volumes: Vec<_> = mounts.iter().map(|mount| mount["Target"].as_str().unwrap().to_owned()).collect();
    let (port, after) = app.ready_after.map_or((OTHER_PORT, 0.0), |after| (PORT, after.as_secs_f64()));
    let mut lines = vec![
        format!("trap '{}' TERM", if app.obeys_term { "exit 0" } else { "" }),
        "n=$(($(ls / | grep -c '^start ') + 1))".into(),
        format!("for d in '' {}; do : > \"$d/start $n\"; done", volumes.join(" ")),
        format!("(sleep {after}; exec nc -lk -p {port} -e cat) &"),
    ];
    for (target, bytes) in &app.connects {
        let bytes = String::from_utf8_lossy(bytes);
        lines.push(format!(
            "(if r=$(printf %s '{bytes}' | nc -w 5 {target} {PORT}); then : > \"/{target} said $r\"; else : > '/{target} failed'; fi) &"
        ));
    }
    match app.prints.first() {
        Some(first) if app.prints.iter().all(|byte| byte == first) => {
            lines.push(format!("head -c {} /dev/zero | tr '\\0' '{}'", app.prints.len(), *first as char))
        }
        _ => lines.push(format!("printf %s '{}'", String::from_utf8_lossy(&app.prints))),
    }
    lines.push(match app.exits_after {
        Some((after, 137)) => format!("sleep {}; exec tail /dev/zero", after.as_secs_f64()),
        Some((after, code)) => format!("sleep {}; exit {code}", after.as_secs_f64()),
        None => "while :; do sleep 3600 & wait $!; done".into(),
    });
    lines.join("\n")
}

/// An image with the helper alone, as a load wants it, and its ID in the
/// containerd store.
fn layout(name: &str, program: &[u8]) -> (String, Vec<u8>) {
    let archive = |files: &[(String, Vec<u8>)]| {
        let mut tar = tar::Builder::new(Vec::new());
        for (path, bytes) in files {
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o555);
            header.set_size(bytes.len() as u64);
            tar.append_data(&mut header, path, bytes.as_slice()).unwrap();
        }
        tar.into_inner().unwrap()
    };
    let id = |bytes: &[u8]| -> String { Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect() };
    let described = |bytes: &[u8], kind: &str| json!({"mediaType": format!("application/vnd.oci.image.{kind}"), "digest": format!("sha256:{}", id(bytes)), "size": bytes.len()});
    let architecture = if cfg!(target_arch = "x86_64") { "amd64" } else { "arm64" };
    let layer = archive(&[("hamn-helper".into(), program.to_vec())]);
    let config = json!({
        "architecture": architecture, "os": "linux", "created": "1970-01-01T00:00:00Z", "config": {"Entrypoint": ["/hamn-helper"], "User": "65532:65532"},
        "rootfs": {"type": "layers", "diff_ids": [format!("sha256:{}", id(&layer))]},
    });
    let config = config.to_string().into_bytes();
    let manifest = json!({
        "schemaVersion": 2, "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": described(&config, "config.v1+json"), "layers": [described(&layer, "layer.v1.tar")],
    });
    let manifest = manifest.to_string().into_bytes();
    let mut listed = described(&manifest, "manifest.v1+json");
    listed["platform"] = json!({"architecture": architecture, "os": "linux"});
    listed["annotations"] = json!({"io.containerd.image.name": format!("docker.io/library/{name}:1"), "org.opencontainers.image.ref.name": "1"});
    let blob = |bytes: &[u8]| (format!("blobs/sha256/{}", id(bytes)), bytes.to_vec());
    let older = json!([{"Config": blob(&config).0, "RepoTags": [format!("{name}:1")], "Layers": [blob(&layer).0]}]);
    let tar = archive(&[
        blob(&config),
        blob(&layer),
        blob(&manifest),
        ("index.json".into(), json!({"schemaVersion": 2, "manifests": [listed]}).to_string().into_bytes()),
        ("oci-layout".into(), br#"{"imageLayoutVersion": "1.0.0"}"#.to_vec()),
        ("manifest.json".into(), older.to_string().into_bytes()),
    ]);
    (format!("sha256:{}", id(&manifest)), tar)
}

/// The host's side of an attachment.
struct Attachment {
    from: ReadHalf<BufReader<Box<dyn Stream>>>,
    to: Option<WriteHalf<BufReader<Box<dyn Stream>>>>,
    out: Vec<u8>,
    err: Vec<u8>,
}
impl Attachment {
    /// `false` at the end.
    async fn piece(&mut self) -> bool {
        let mut header = [0; 8];
        if self.from.read_exact(&mut header).await.is_err() {
            return false;
        }
        let mut piece = vec![0; u32::from_be_bytes(header[4..].try_into().unwrap()) as usize];
        self.from.read_exact(&mut piece).await.unwrap();
        match header[..4] {
            [1, 0, 0, 0] => self.out.extend(piece),
            [2, 0, 0, 0] => self.err.extend(piece),
            _ => panic!("{header:?}"),
        }
        true
    }
    async fn rest(&mut self) {
        let read = async { while self.piece().await {} };
        tokio::time::timeout(LONG, read).await.expect("the attachment ends");
    }
    /// Reads until standard output is `expected`, which it has to start with all
    /// the time.
    async fn says(&mut self, expected: &[u8]) {
        let read = async {
            while self.out.len() < expected.len() {
                assert!(self.piece().await, "ended after {:?}, {}", self.out, String::from_utf8_lossy(&self.err));
                assert!(
                    expected.starts_with(&self.out) || self.out.len() > expected.len(),
                    "{:?} for {expected:?}",
                    self.out
                );
            }
        };
        let waited = tokio::time::timeout(LONG, read).await;
        assert!(waited.is_ok(), "{:?} instead of {expected:?}", self.out);
        assert_eq!(self.out, expected);
        self.out.clear();
    }
    async fn line(&mut self) -> String {
        let read = async {
            loop {
                if let Some(end) = self.out.iter().position(|byte| *byte == b'\n') {
                    return String::from_utf8(self.out.drain(..=end).collect()).unwrap().trim_end().to_owned();
                }
                assert!(self.piece().await, "ended: {}", String::from_utf8_lossy(&self.err));
            }
        };
        tokio::time::timeout(LONG, read).await.expect("a line")
    }
    async fn send(&mut self, bytes: &[u8]) {
        let to = self.to.as_mut().unwrap();
        to.write_all(bytes).await.unwrap();
        to.flush().await.unwrap();
    }
    /// The end of the container's standard input.
    async fn end_input(&mut self) {
        self.to.take().unwrap().shutdown().await.unwrap();
    }
}

fn status(message: &http::Message) -> u16 {
    message.first.split(' ').nth(1).unwrap().parse().unwrap()
}
fn merge(into: &mut Value, more: Value) {
    match (into, more) {
        (Value::Object(into), Value::Object(more)) => {
            more.into_iter().for_each(|(name, value)| merge(into.entry(name).or_insert(Value::Null), value))
        }
        (into, more) => *into = more,
    }
}
fn escaped(text: &str) -> String {
    let byte =
        |byte: u8| if byte.is_ascii_alphanumeric() { (byte as char).to_string() } else { format!("%{byte:02X}") };
    text.bytes().map(byte).collect()
}
fn unpacked(tar: &[u8]) -> Vec<(String, Node)> {
    let mut archive = tar::Archive::new(tar);
    let entries = archive.entries().unwrap().map(|entry| {
        let mut entry = entry.unwrap();
        let (path, header) = (entry.path().unwrap().to_string_lossy().into_owned(), entry.header().clone());
        let node = match header.entry_type() {
            tar::EntryType::Directory => Node::Folder(header.uid().unwrap(), header.gid().unwrap()),
            tar::EntryType::Symlink => Node::Link(entry.link_name().unwrap().unwrap().to_string_lossy().into_owned()),
            _ => {
                let mut text = String::new();
                entry.read_to_string(&mut text).unwrap();
                Node::File(text)
            }
        };
        (path, node)
    });
    entries.collect()
}
async fn eventually(what: &str, mut look: impl AsyncFnMut() -> bool) {
    let start = Instant::now();
    while !look().await {
        assert!(start.elapsed() < LONG, "never: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
#[track_caller]
fn refused(answer: (u16, Value), status: u16, part: &str) {
    let message = answer.1["message"].as_str().unwrap_or_default();
    assert!(answer.0 == status && message.contains(part), "{} {} instead of {status} {part}", answer.0, answer.1);
}
#[track_caller]
fn state(inspected: &Value, status: &str, code: i64) {
    let state = &inspected["State"];
    assert_eq!((state["Status"].as_str().unwrap(), state["ExitCode"].as_i64().unwrap()), (status, code), "{state}");
}
fn ends_with(code: i64) -> App {
    App { exits_after: Some((Duration::ZERO, code)), ..Default::default() }
}

// ---- the rules ----

async fn a_container_starts_and_stops_and_starts_again(on: On) {
    let name = on.name("a");
    let id = on.service(&name, &App::default(), json!({})).await;
    let made = on.inspect(&name).await;
    assert_eq!((&made["Id"], &made["Name"]), (&json!(id), &json!(format!("/{name}"))));
    state(&made, "created", 0);
    assert_eq!(on.post(&format!("/containers/{name}/stop?t=1")).await.0, 304);
    refused(on.post(&format!("/containers/{name}/kill")).await, 409, "is not running");

    on.start(&id).await;
    state(&on.inspect(&name).await, "running", 0);
    assert_eq!(on.post(&format!("/containers/{name}/start")).await.0, 304);
    refused(on.delete(&format!("/containers/{name}")).await, 409, "container is running");
    on.wrote(&name, "start 1").await;

    assert_eq!(on.post(&format!("/containers/{name}/stop?t=30")).await.0, 204);
    state(&on.inspect(&name).await, "exited", 0);
    assert_eq!(on.post(&format!("/containers/{name}/stop?t=1")).await.0, 304);
    on.start(&name).await;
    on.wrote(&name, "start 2").await;
    on.wrote(&name, "start 1").await;

    assert_eq!(on.delete(&format!("/containers/{name}?force=1")).await.0, 204);
    refused(on.get(&format!("/containers/{name}/json")).await, 404, "No such container");
    refused(on.delete(&format!("/containers/{name}")).await, 404, "No such container");
    // Another one with the name has another ID and an empty disk.
    assert_ne!(on.started(&name, &App::default(), json!({})).await, id);
    on.wrote(&name, "start 1").await;
    assert_eq!(on.raw("HEAD", &format!("/containers/{name}/archive?path=/start%202"), "", b"").await.0, 404);
}

async fn a_container_that_is_not_there_is_404(on: On) {
    let name = on.name("none");
    for (method, what) in [("GET", "/json"), ("POST", "/start"), ("POST", "/stop"), ("POST", "/wait"), ("DELETE", "")] {
        refused(on.ask(method, &format!("/containers/{name}{what}"), Value::Null).await, 404, "No such container");
    }
    refused(on.post(&format!("/containers/{name}/kill")).await, 404, "No such container");
    // The one answer that is not JSON.
    let (status, message) = on.raw("POST", &format!("/containers/{name}/attach?stream=1&stdout=1"), "", b"").await;
    assert_eq!((status, message.headers["content-type"].as_str()), (404, "application/vnd.docker.raw-stream"));
    assert_eq!(message.body, format!("No such container: {name}\r\n").into_bytes());
    refused(
        on.ask("POST", &format!("/containers/{name}/update"), json!({"Memory": 64 << 20})).await,
        404,
        "No such container",
    );
    refused(on.get(&format!("/containers/{name}/archive?path=/")).await, 404, "No such container");
}

async fn creation_is_refused_for_what_the_engine_lacks(on: On) {
    let (app, name) = (App::default(), on.name("a"));
    let id = on.service(&name, &app, json!({})).await;
    refused(on.create(&name, &app, json!({})).await, 409, &id);
    let other = on.name("b");
    let cpus = json!({"HostConfig": {"NanoCpus": 1_000_000_000_000u64}});
    refused(on.create(&other, &app, cpus.clone()).await, 400, "range of CPUs is from 0.01 to ");
    refused(on.create(&other, &app, json!({"HostConfig": {"Memory": 5 << 20}})).await, 400, "Minimum memory limit");
    refused(on.create(&other, &app, json!({"Image": on.name("no-image")})).await, 404, "No such image");
    let platform = format!("/containers/create?name={other}&platform=linux/s390x");
    let there = if on.fake.is_some() { "app" } else { &on.image };
    refused(on.ask("POST", &platform, json!({"Image": there})).await, 404, "does not provide the specified platform");
    // The network is not looked at before the start.
    on.service(&other, &app, json!({"HostConfig": {"NetworkMode": on.name("no-network")}})).await;
}

async fn a_term_is_obeyed_or_followed_by_a_kill(on: On) {
    let deaf = App { obeys_term: false, ..Default::default() };
    for (what, app, grace, code) in [("obeys", App::default(), 30, 0), ("deaf", deaf, 2, 137)] {
        let name = on.name(what);
        on.started(&name, &app, json!({})).await;
        on.wrote(&name, "start 1").await;
        let start = Instant::now();
        assert_eq!(on.post(&format!("/containers/{name}/stop?t={grace}")).await.0, 204);
        assert_eq!(start.elapsed() >= Duration::from_secs(grace), code == 137, "{what} {:?}", start.elapsed());
        let ended = on.inspect(&name).await;
        state(&ended, "exited", code);
        assert_eq!(ended["State"]["OOMKilled"], false);
    }
}

async fn an_end_has_a_code_that_every_wait_tells(on: On) {
    let name = on.name("a");
    let late = App { exits_after: Some((Duration::from_secs(1), 7)), ..Default::default() };
    on.service(&name, &late, json!({})).await;
    let wait = |condition: &'static str| {
        let (on, path) = (on.clone(), format!("/containers/{}/wait?condition={condition}", on.name("a")));
        tokio::spawn(async move { on.post(&path).await })
    };
    // Before the first start it does not run.
    assert_eq!(wait("not-running").await.unwrap().1["StatusCode"], 0);
    let (mut head, mut stream) =
        on.sent("POST", &format!("/containers/{name}/wait?condition=next-exit"), "", b"").await;
    assert_eq!(status(&head), 200, "the headers come before the end");
    on.start(&name).await;
    let running = wait("not-running");
    http::body(&mut stream, &mut head, http::Body::ToTheEnd).await.unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&head.body).unwrap()["StatusCode"], 7);
    assert_eq!(running.await.unwrap(), (200, json!({"StatusCode": 7})));
    assert_eq!(wait("").await.unwrap().1["StatusCode"], 7);
    state(&on.inspect(&name).await, "exited", 7);

    let gone = wait("removed");
    let next = wait("next-exit");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!gone.is_finished() && !next.is_finished());
    next.abort();
    assert_eq!(on.delete(&format!("/containers/{name}")).await.0, 204);
    assert_eq!(gone.await.unwrap(), (200, json!({"StatusCode": 7})));
}

async fn memory_beyond_the_limit_is_told(on: On) {
    let name = on.name("a");
    let limits = json!({"HostConfig": {"Memory": 16 << 20, "MemorySwap": 16 << 20}});
    on.service(&name, &ends_with(137), limits).await;
    // The real one misses it at times, so that only `true` says something.
    for _ in 0..10 {
        on.start(&name).await;
        on.post(&format!("/containers/{name}/wait")).await;
        let ended = on.inspect(&name).await;
        state(&ended, "exited", 137);
        if ended["State"]["OOMKilled"] == true {
            return;
        }
    }
    panic!("never told");
}

async fn an_attachment_gets_all_from_the_first_byte(on: On) {
    let name = on.name("a");
    let prints = vec![b'x'; 1 << 20];
    on.service(&name, &App { prints: prints.clone(), ..ends_with(0) }, json!({})).await;
    for start in 1..=2 {
        let (mut one, mut other) = (on.attach(&name).await, on.attach(&name).await);
        on.start(&name).await;
        tokio::join!(one.rest(), other.rest());
        assert!(one.out == prints && other.out == prints, "start {start}: {} {}", one.out.len(), other.out.len());
    }
    // What was said before is not said again.
    let late = on.name("late");
    on.started(&late, &App { prints: b"early".to_vec(), ..Default::default() }, json!({})).await;
    on.wrote(&late, "start 1").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut attachment = on.attach(&late).await;
    assert_eq!(on.post(&format!("/containers/{late}/stop?t=10")).await.0, 204);
    attachment.rest().await;
    assert_eq!(attachment.out, b"");
}

async fn an_unread_attachment_keeps_a_container(on: On) {
    let kept = async |what: &str, method: &'static str, change: &str| {
        let name = on.name(what);
        on.service(&name, &App { prints: vec![b'x'; 32 << 20], ..Default::default() }, json!({})).await;
        let mut attachment = on.attach(&name).await;
        on.start(&name).await;
        // Until all that is between the two is full: what fits there does not
        // keep it.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let (asked, path) = (on.clone(), format!("/containers/{name}{change}"));
        let change = tokio::spawn(async move { asked.ask(method, &path, Value::Null).await });
        tokio::time::sleep(Duration::from_secs(2)).await;
        if change.is_finished() {
            attachment.rest().await;
            panic!("{name}: {:?} with {} bytes that nobody had read", change.await, attachment.out.len());
        }
        // Nothing about this container is answered, and lists say that it runs.
        let paths =
            ["json", "stats?stream=0&one-shot=1", "archive?path=/"].map(|path| format!("/containers/{name}/{path}"));
        let answers = paths.iter().map(|path| tokio::time::timeout(Duration::from_secs(1), on.get(path)));
        for (path, answer) in paths.iter().zip(join_all(answers).await) {
            assert!(answer.is_err(), "{path}: {answer:?}");
        }
        let filter = escaped(&json!({"name": [name]}).to_string());
        assert_eq!(on.get(&format!("/containers/json?filters={filter}")).await.1[0]["State"], "running", "{name}");
        drop(attachment);
        assert_eq!(change.await.unwrap().0, 204, "{name}");
    };
    tokio::join!(
        kept("stopped", "POST", "/stop?t=1"),
        kept("killed", "POST", "/kill"),
        kept("removed", "DELETE", "?force=1")
    );
}

async fn standard_input_ends_with_its_client(on: On) {
    let helper = on.helper().await;
    let name = on.name("a");
    let mut attachment = on.role(&name, &helper, &["receive", "9000"], json!({})).await;
    assert!(attachment.line().await.starts_with("ready "));
    attachment.end_input().await;
    assert_eq!(on.post(&format!("/containers/{name}/wait")).await.1["StatusCode"], 0);
    // The next start has a standard input again.
    let mut attachment = on.attach(&name).await;
    on.start(&name).await;
    assert!(attachment.line().await.starts_with("ready "));
    drop(attachment);
    assert_eq!(on.post(&format!("/containers/{name}/wait")).await.1["StatusCode"], 0);
}

async fn a_container_can_remove_itself(on: On) {
    let (name, volume) = (on.name("a"), on.name("kept"));
    let config = json!({"Volumes": {"/own": {}}, "HostConfig": {
        "AutoRemove": true, "Mounts": [{"Type": "volume", "Source": volume, "Target": "/kept"}],
    }});
    on.service(&name, &ends_with(3), config).await;
    let own = on.inspect(&name).await["Mounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|mount| mount["Destination"] == "/own")
        .unwrap()["Name"]
        .clone();
    let removed = {
        let (on, path) = (on.clone(), format!("/containers/{name}/wait?condition=removed"));
        tokio::spawn(async move { on.post(&path).await })
    };
    tokio::time::sleep(Duration::from_millis(300)).await;
    on.start(&name).await;
    assert_eq!(removed.await.unwrap().1["StatusCode"], 3);
    refused(on.get(&format!("/containers/{name}/json")).await, 404, "No such container");
    refused(on.get(&format!("/volumes/{}", own.as_str().unwrap())).await, 404, "no such volume");
    assert_eq!(on.get(&format!("/volumes/{volume}")).await.0, 200);
    // A start that fails removes it too.
    let missing = json!({"HostConfig": {"AutoRemove": true, "NetworkMode": on.name("no-network")}});
    on.service(&name, &ends_with(0), missing).await;
    refused(on.post(&format!("/containers/{name}/start")).await, 404, "not found");
    refused(on.get(&format!("/containers/{name}/json")).await, 404, "No such container");
}

async fn removal_takes_anonymous_volumes_only(on: On) {
    for all in [false, true] {
        let (name, volume) = (on.name("a"), on.name("kept"));
        let config = json!({"Volumes": {"/own": {}}, "HostConfig": {"Mounts": [{"Type": "volume", "Source": volume, "Target": "/kept"}]}});
        on.service(&name, &App::default(), config).await;
        let mounts = on.inspect(&name).await["Mounts"].clone();
        let own = mounts.as_array().unwrap().iter().find(|mount| mount["Destination"] == "/own").unwrap()["Name"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(on.delete(&format!("/containers/{name}?v={}", all as u8)).await.0, 204);
        assert_eq!(on.get(&format!("/volumes/{volume}")).await.0, 200);
        assert_eq!(on.get(&format!("/volumes/{own}")).await.0, if all { 404 } else { 200 });
        on.delete(&format!("/volumes/{own}")).await;
    }
    // One that another container has stays, and neither request is an error.
    let (name, other) = (on.name("a"), on.name("b"));
    on.service(&name, &App::default(), json!({"Volumes": {"/own": {}}})).await;
    let own = on.inspect(&name).await["Mounts"][0]["Name"].as_str().unwrap().to_owned();
    let theirs = json!({"HostConfig": {"Mounts": [{"Type": "volume", "Source": own, "Target": "/theirs"}]}});
    on.service(&other, &App::default(), theirs).await;
    assert_eq!(on.delete(&format!("/containers/{name}?v=1")).await.0, 204);
    refused(on.delete(&format!("/volumes/{own}")).await, 409, "volume is in use");
    assert_eq!(on.delete(&format!("/containers/{other}?v=1")).await.0, 204);
    assert_eq!(on.delete(&format!("/volumes/{own}")).await.0, 204);
}

async fn a_change_goes_on_without_its_client(on: On) {
    let name = on.name("a");
    on.started(&name, &App { obeys_term: false, ..Default::default() }, json!({})).await;
    on.wrote(&name, "start 1").await;
    let mut stream = on.open().await;
    let first = format!("POST /v1.44/containers/{name}/stop?t=2 HTTP/1.1");
    http::send(&mut stream, &first, &[("Host", "engine".into()), ("Content-Length", "0".into())], b"").await.unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(stream);
    state(&on.inspect(&name).await, "running", 0);
    eventually("the stop", async || on.inspect(&name).await["State"]["Running"] == false).await;
    state(&on.inspect(&name).await, "exited", 137);
}

async fn limits_change_together(on: On) {
    let name = on.name("a");
    let path = format!("/containers/{name}/update");
    on.started(
        &name,
        &App::default(),
        json!({"HostConfig": {"Memory": 64 << 20, "MemorySwap": 64 << 20, "NanoCpus": 500_000_000}}),
    )
    .await;
    let limits = async || {
        let host = on.inspect(&name).await["HostConfig"].clone();
        ["Memory", "MemorySwap", "NanoCpus"].map(|member| host[member].as_i64().unwrap())
    };
    refused(on.ask("POST", &path, json!({"Memory": 96 << 20})).await, 409, "update the memoryswap at the same time");
    refused(on.ask("POST", &path, json!({"NanoCpus": 1_000_000_000_000u64})).await, 400, "range of CPUs");
    assert_eq!(limits().await, [64 << 20, 64 << 20, 500_000_000]);
    let both = json!({"Memory": 96 << 20, "MemorySwap": 96 << 20});
    assert_eq!(on.ask("POST", &path, both).await, (200, json!({"Warnings": null})));
    assert_eq!(limits().await, [96 << 20, 96 << 20, 500_000_000]);
    assert_eq!(on.ask("POST", &path, json!({"NanoCpus": 250_000_000})).await.0, 200);
    assert_eq!(limits().await, [96 << 20, 96 << 20, 250_000_000]);
}

async fn names_move(on: On) {
    let (old, new) = (on.name("old"), on.name("new"));
    let id = on.service(&old, &App::default(), json!({})).await;
    assert_eq!(on.post(&format!("/containers/{old}/rename?name={new}")).await.0, 204);
    assert_eq!(on.inspect(&new).await["Id"], json!(id));
    refused(on.get(&format!("/containers/{old}/json")).await, 404, "No such container");
    on.service(&old, &App::default(), json!({})).await;
    refused(on.post(&format!("/containers/{old}/rename?name={new}")).await, 409, "already in use");
}

async fn lists_are_filtered(on: On) {
    let (still, runs) = (on.name("still"), on.name("runs"));
    let label = |value: &str| json!({"Labels": {"hamn-rules-kind": value}});
    on.service(&still, &App::default(), label("one")).await;
    on.started(&runs, &App::default(), label("two")).await;
    let names = async |query: &str, filters: Value| {
        let filters = escaped(&filters.to_string());
        let (status, found) = on.get(&format!("/containers/json?{query}filters={filters}")).await;
        assert_eq!(status, 200, "{found}");
        found
            .as_array()
            .unwrap()
            .iter()
            .map(|one| one["Names"][0].as_str().unwrap().to_owned())
            .collect::<BTreeSet<_>>()
    };
    let of = |names: &[&String]| names.iter().map(|name| format!("/{name}")).collect::<BTreeSet<_>>();
    let rule = format!("hamn-rules={}", on.rule);
    assert_eq!(names("", json!({"label": [rule]})).await, of(&[&runs]));
    assert_eq!(names("all=1&", json!({"label": [rule]})).await, of(&[&still, &runs]));
    assert_eq!(names("all=true&", json!({"label": [rule, "hamn-rules-kind=one"]})).await, of(&[&still]));
    assert_eq!(names("all=1&", json!({"label": [rule, "hamn-rules-kind"]})).await, of(&[&still, &runs]));
    assert_eq!(names("all=1&", json!({"label": ["hamn-rules-kind=none"]})).await, of(&[]));
    assert_eq!(names("all=1&", json!({"name": [on.name("st")]})).await, of(&[&still]));
    on.network(&on.name("net"), &on.range(0)).await;
    let path = |filter: Value| format!("/networks?filters={}", escaped(&filter.to_string()));
    let found = on.get(&path(json!({"label": [rule]}))).await.1;
    assert_eq!((found.as_array().unwrap().len(), &found[0]["Name"]), (1, &json!(on.name("net"))));
    assert_eq!(on.get(&path(json!({"label": ["hamn-rules=none"]}))).await.1, json!([]));
}

async fn networks_do_not_overlap(on: On) {
    let name = on.name("a");
    let id = on.network(&name, &on.range(0)).await;
    let create = async |name: &str, range: &str| {
        on.ask("POST", "/networks/create", json!({"Name": name, "IPAM": {"Config": [{"Subnet": range}]}})).await
    };
    refused(create(&name, &on.range(1)).await, 409, "already exists");
    let whole = on.range(0).replace("/28", "/24");
    for range in [&on.range(0), &whole] {
        refused(create(&on.name("b"), range).await, 403, "Pool overlaps with other one on this address space");
    }
    for asked in [&name, &id] {
        let (status, found) = on.get(&format!("/networks/{asked}")).await;
        assert_eq!(
            (status, &found["Id"], &found["IPAM"]["Config"][0]["Subnet"]),
            (200, &json!(id), &json!(on.range(0)))
        );
    }
    assert_eq!(on.delete(&format!("/networks/{id}")).await.0, 204);
    refused(on.get(&format!("/networks/{name}")).await, 404, "not found");
    refused(on.delete(&format!("/networks/{name}")).await, 404, "not found");
    assert_ne!(on.network(&name, &on.range(0)).await, id);
    // Without a range the engine finds one.
    let (status, _) = on.ask("POST", "/networks/create", json!({"Name": on.name("b")})).await;
    assert_eq!(status, 201);
    assert!(on.get(&format!("/networks/{}", on.name("b"))).await.1["IPAM"]["Config"][0]["Subnet"].is_string());
    refused(on.delete("/networks/bridge").await, 403, "pre-defined network");
}

async fn a_network_is_kept_by_what_runs(on: On) {
    let (net, name) = (on.name("net"), on.name("a"));
    on.network(&net, &on.range(0)).await;
    on.started(&name, &App::default(), json!({"HostConfig": {"NetworkMode": net}})).await;
    refused(on.delete(&format!("/networks/{net}")).await, 403, "has active endpoints");
    let body = json!({"Container": name});
    refused(on.ask("POST", &format!("/networks/{net}/connect"), body.clone()).await, 403, "already exists in network");
    refused(on.ask("POST", &format!("/networks/{}/connect", on.name("none")), body).await, 404, "not found");
    assert_eq!(on.post(&format!("/containers/{name}/stop?t=10")).await.0, 204);
    assert_eq!(on.delete(&format!("/networks/{net}")).await.0, 204);
}

async fn a_container_finds_its_network_at_its_start(on: On) {
    let (net, name, other) = (on.name("net"), on.name("a"), on.name("other"));
    let start = format!("/containers/{name}/start");
    let old = on.network(&net, &on.range(0)).await;
    on.service(&name, &App::default(), json!({"HostConfig": {"NetworkMode": net}})).await;
    let entry = async |network: &str| on.inspect(&name).await["NetworkSettings"]["Networks"][network].clone();
    assert_eq!(entry(&net).await["NetworkID"], "");
    on.start(&name).await;
    let there = entry(&net).await;
    assert_eq!(there["NetworkID"], json!(old));
    assert!(there["IPAddress"].as_str().unwrap().starts_with("10.201."), "{there}");
    assert_eq!(on.post(&format!("/containers/{name}/stop?t=10")).await.0, 204);
    assert_eq!(
        (entry(&net).await["NetworkID"].clone(), entry(&net).await["IPAddress"].clone()),
        (json!(old), json!(""))
    );

    // Another network with the name is not the one that it knows.
    assert_eq!(on.delete(&format!("/networks/{net}")).await.0, 204);
    let new = on.network(&net, &on.range(0)).await;
    let mut attachment = on.attach(&name).await;
    refused(on.post(&start).await, 404, &format!("network {old} not found"));
    attachment.rest().await;
    let failed = on.inspect(&name).await;
    state(&failed, "exited", 128);
    assert!(failed["State"]["Error"].as_str().unwrap().contains(&old));
    let connect =
        async |network: &str, body: Value| on.ask("POST", &format!("/networks/{network}/connect"), body).await.0;
    let link = json!({"Container": name, "EndpointConfig": {"IPAMConfig": {"LinkLocalIPs": ["169.254.100.8"]}}});
    assert_eq!(connect(&new, link).await, 200);
    let given = entry(&net).await;
    assert_eq!((&given["NetworkID"], &given["IPAMConfig"]["LinkLocalIPs"]), (&json!(""), &json!(["169.254.100.8"])));
    on.start(&name).await;
    assert_eq!(entry(&net).await["NetworkID"], json!(new));

    // A second network, while it runs.
    on.network(&other, &on.range(1)).await;
    assert_eq!(connect(&other, json!({"Container": name})).await, 200);
    assert_ne!(entry(&other).await["IPAddress"], "");
    let disconnect = async |network: &str| {
        on.ask("POST", &format!("/networks/{network}/disconnect"), json!({"Container": name})).await
    };
    assert_eq!(disconnect(&other).await.0, 200);
    assert_eq!(on.post(&format!("/containers/{name}/stop?t=10")).await.0, 204);
    assert_eq!(disconnect(&net).await.0, 200);
    refused(disconnect(&net).await, 500, "is not connected to the network");

    // Nobody looks whether the network is there until the start.
    let none = on.name("none");
    assert_eq!(connect(&none, json!({"Container": name})).await, 200);
    refused(on.post(&start).await, 404, &format!("network {none} not found"));
}

async fn a_network_namespace_is_shared(on: On) {
    let (name, joined) = (on.name("a"), on.name("joined"));
    let id = on.service(&name, &App::default(), json!({})).await;
    let join = json!({"HostConfig": {"NetworkMode": format!("container:{name}")}});
    on.service(&joined, &App::default(), join).await;
    let made = on.inspect(&joined).await;
    assert_eq!(made["HostConfig"]["NetworkMode"], json!(format!("container:{id}")));
    assert_eq!(made["NetworkSettings"]["Networks"], json!({}));
    refused(
        on.post(&format!("/containers/{joined}/start")).await,
        409,
        "cannot join network namespace of a non running container",
    );
    state(&on.inspect(&joined).await, "created", 128);
    on.start(&name).await;
    on.start(&joined).await;
    // The first may end before the second.
    assert_eq!(on.delete(&format!("/containers/{name}?force=1")).await.0, 204);
    state(&on.inspect(&joined).await, "running", 0);
    assert_eq!(on.post(&format!("/containers/{joined}/stop?t=10")).await.0, 204);
    refused(on.post(&format!("/containers/{joined}/start")).await, 500, "No such container");
}

async fn volumes_stay_as_they_were_made(on: On) {
    let (volume, name, by_container) = (on.name("v"), on.name("a"), on.name("w"));
    let create =
        async |label: &str| on.ask("POST", "/volumes/create", json!({"Name": volume, "Labels": {"kind": label}})).await;
    for label in ["first", "second"] {
        let (status, made) = create(label).await;
        assert_eq!((status, &made["Name"], &made["Labels"]["kind"]), (201, &json!(volume), &json!("first")));
    }
    let mounts = json!([{"Type": "volume", "Source": volume, "Target": "/one"}, {"Type": "volume", "Source": by_container, "Target": "/two"}]);
    let config = json!({"HostConfig": {"Mounts": mounts}});
    let id = on.started(&name, &App::default(), config.clone()).await;
    assert_eq!(on.get(&format!("/volumes/{by_container}")).await.1["Labels"], Value::Null);
    on.wrote(&name, "start 1").await;
    refused(on.delete(&format!("/volumes/{volume}")).await, 409, &format!("volume is in use - [{id}]"));
    assert_eq!(on.delete(&format!("/containers/{name}?force=1&v=1")).await.0, 204);
    // Another container finds what the first one wrote.
    on.service(&name, &App::default(), config).await;
    let (status, message) = on.raw("GET", &format!("/containers/{name}/archive?path=/one"), "", b"").await;
    assert_eq!(status, 200);
    let names: Vec<_> = unpacked(&message.body).into_iter().map(|entry| entry.0).collect();
    assert_eq!(names, ["one/", "one/start 1"]);
    assert_eq!(on.delete(&format!("/containers/{name}")).await.0, 204);
    assert_eq!(on.delete(&format!("/volumes/{volume}")).await.0, 204);
    refused(on.get(&format!("/volumes/{volume}")).await, 404, "no such volume");
    refused(on.delete(&format!("/volumes/{volume}")).await, 404, "no such volume");
}

fn linked() -> [(&'static str, Node); 7] {
    [
        ("/srv", Node::Folder(0, 0)),
        ("/srv/real", Node::Folder(70, 71)),
        ("/srv/real/file", Node::File("text".into())),
        ("/link", Node::Link("/srv/next".into())),
        ("/srv/next", Node::Link("real".into())),
        ("/loop", Node::Link("/loop".into())),
        ("/file", Node::File("text".into())),
    ]
}

async fn archives_follow_links(on: On) {
    let (image, name) = (on.name("image"), on.name("a"));
    on.files(&image, "", &[], &linked()).await;
    on.service(&name, &App::default(), json!({"Image": image})).await;
    let at = |path: &str| format!("/containers/{name}/archive?path={}", escaped(path));
    let stat = async |path: &str| {
        let (status, message) = on.raw("HEAD", &at(path), "", b"").await;
        let told =
            message.headers.get("x-docker-container-path-stat").map(|text| BASE64_STANDARD.decode(text).unwrap());
        (status, told.map_or(Value::Null, |told| serde_json::from_slice(&told).unwrap()))
    };
    let of = async |path: &str| {
        let (status, told) = stat(path).await;
        assert_eq!(status, 200, "{path}");
        (
            told["name"].as_str().unwrap().to_owned(),
            told["mode"].as_u64().unwrap() as u32,
            told["linkTarget"].as_str().unwrap().to_owned(),
        )
    };
    assert_eq!(of("/srv/real").await, ("real".into(), 0x8000_01ed, "".into()));
    // Through both links at once.
    assert_eq!(of("/link").await, ("link".into(), 0x0800_01ff, "/srv/real".into()));
    assert_eq!(of("/srv/next").await, ("next".into(), 0x0800_01ff, "/srv/real".into()));
    assert_eq!(stat("/none").await.0, 404);
    assert_eq!(stat("/loop").await.0, 500);
    refused(on.get(&at("/none")).await, 404, "Could not find the file /none in container");
    refused(on.get(&at("")).await, 400, "cannot be empty");

    let entries = async |path: &str| unpacked(&on.raw("GET", &at(path), "", b"").await.1.body);
    let folder = |name: &str| {
        vec![(format!("{name}/"), Node::Folder(70, 71)), (format!("{name}/file"), Node::File("text".into()))]
    };
    assert_eq!(entries("/srv/real").await, folder("real"));
    assert_eq!(entries("/link/").await, folder("link"));
    assert_eq!(entries("/link").await, [("link".into(), Node::Link("/srv/next".into()))]);
    assert_eq!(entries("/link/file").await, [("file".into(), Node::File("text".into()))]);
}

async fn archives_change_owners(on: On) {
    let (image, name, volume) = (on.name("image"), on.name("a"), on.name("v"));
    on.files(&image, "", &[], &linked()).await;
    let mount = |target: &str, own: bool| {
        json!({"Image": image, "HostConfig": {"Mounts": [
            {"Type": "volume", "Source": volume, "Target": target, "VolumeOptions": {"NoCopy": own}},
        ]}})
    };
    let at = |path: &str| format!("/containers/{name}/archive?path={}", escaped(path));
    let put = async |path: &str, entry: &str| {
        let tar = packed(&[(entry.trim_end_matches('/').to_owned(), Node::Folder(70, 71))], 0);
        on.raw("PUT", &at(path), "application/x-tar", &tar).await
    };
    let owner = async |path: &str| unpacked(&on.raw("GET", &at(path), "", b"").await.1.body).remove(0).1;

    on.service(&name, &App::default(), mount("/srv/real", true)).await;
    assert_eq!(owner("/srv/real").await, Node::Folder(0, 0));
    // The folder that is unpacked into is not changed, only what is below.
    assert_eq!(put("/srv/real", ".").await.0, 200);
    assert_eq!(owner("/srv/real").await, Node::Folder(0, 0));
    assert_eq!(put("/srv", "real").await.0, 200);
    assert_eq!(owner("/srv/real").await, Node::Folder(70, 71));
    assert_eq!(put("/none", "a").await.0, 404);
    assert_eq!(put("/file", "a").await.0, 400);
    assert_eq!(on.raw("PUT", &at("/srv"), "application/x-tar", &[1; 700]).await.0, 500);
    // It is the volume's own.
    on.delete(&format!("/containers/{name}")).await;
    on.service(&name, &App::default(), mount("/other", true)).await;
    assert_eq!(owner("/other").await, Node::Folder(70, 71));
    on.delete(&format!("/containers/{name}")).await;
    on.delete(&format!("/volumes/{volume}")).await;

    // An empty volume takes the owner of the image's folder unless told not to.
    on.service(&name, &App::default(), mount("/srv/real", false)).await;
    assert_eq!(owner("/srv/real").await, Node::Folder(70, 71));
    on.delete(&format!("/containers/{name}")).await;
    on.delete(&format!("/volumes/{volume}")).await;

    // At a link the folder takes the place of the link, where the volume then
    // is, with the owner that it had.
    on.service(&name, &App::default(), mount("/link", true)).await;
    assert_eq!(owner("/srv/real").await, Node::Folder(0, 0));
    assert_eq!(put("/", "link").await.0, 200);
    assert_eq!(owner("/link").await, Node::Folder(0, 0));
    assert_eq!(owner("/srv/real").await, Node::Folder(70, 71));
}

/// Found with `copyUIDGID`: the numbers that the image has for the user, in
/// place of those of the tar.
async fn archives_give_to_the_user(on: On) {
    let (image, name) = (on.name("image"), on.name("a"));
    let files = [
        ("/etc", Node::Folder(0, 0)),
        ("/etc/passwd", Node::File("root:x:0:0::/:\napp:x:70:71::/:\n12:x:34:56::/:\n".into())),
        ("/etc/group", Node::File("root:x:0:\nother:x:77:\n".into())),
        ("/data", Node::Folder(0, 0)),
    ];
    on.files(&image, "", &[], &files).await;
    let at = |path: &str| format!("/containers/{name}/archive?path={path}");
    let volume = json!([{"Type": "volume", "Source": on.name("v"), "Target": "/data", "VolumeOptions": {"NoCopy": true}}]);
    for (user, expected) in [
        ("app", Ok((70, 71))),
        ("70", Ok((70, 71))),
        ("app:other", Ok((70, 77))),
        ("app:78", Ok((70, 78))),
        ("5555", Ok((5555, 0))),
        // A number is one, whatever users are called.
        ("12", Ok((12, 0))),
        ("", Ok((5, 6))),
        ("nobody-here", Err("failed to look up user")),
        ("app:nobody-here", Err("failed to look up group")),
    ] {
        on.service(&name, &App::default(), json!({"Image": image, "User": user, "HostConfig": {"Mounts": volume}})).await;
        let read = async || {
            let (_, message) = on.raw("GET", &at("/data"), "", b"").await;
            let head = tar::Header::from_byte_slice(&message.body[..512]);
            (head.uid().unwrap(), head.gid().unwrap(), head.mtime().unwrap())
        };
        let before = read().await;
        assert_eq!((before.0, before.1), (0, 0), "{user}");
        let tar = packed(&[("data".into(), Node::Folder(5, 6))], 1);
        let (status, message) = on.raw("PUT", &(at("/") + "&copyUIDGID=true"), "application/x-tar", &tar).await;
        match expected {
            Ok((owner, group)) => {
                assert_eq!((status, read().await), (200, (owner, group, 1)), "{user}");
            }
            Err(why) => {
                assert!(String::from_utf8_lossy(&message.body).contains(why), "{user}");
                assert_eq!((status, read().await), (400, before), "{user}");
            }
        }
        on.delete(&format!("/containers/{name}")).await;
        on.delete(&format!("/volumes/{}", on.name("v"))).await;
    }
}

async fn a_user_has_to_exist(on: On) {
    let (image, name) = (on.name("image"), on.name("a"));
    on.files(
        &image,
        "nobody-here",
        &["/data"],
        &[("/etc", Node::Folder(0, 0)), ("/etc/passwd", Node::File("root:x:0:0::/:/\n".into()))],
    )
    .await;
    let config = on.get(&format!("/images/{image}/json")).await.1["Config"].clone();
    assert_eq!((&config["User"], &config["Volumes"]), (&json!("nobody-here"), &json!({"/data": {}})));
    on.service(&name, &App::default(), json!({"Image": image})).await;
    refused(on.post(&format!("/containers/{name}/start")).await, 500, "unable to find user nobody-here");
    let failed = on.inspect(&name).await;
    state(&failed, "created", 128);
    assert_eq!(failed["Config"]["User"], "nobody-here");
    assert_eq!(failed["Mounts"][0]["Destination"], "/data");
}

async fn images_have_names(on: On) {
    let (first, second) = (on.name("first"), on.name("second"));
    on.files(&first, "", &[], &[("/one", Node::File("1".into()))]).await;
    on.files(&second, "", &[], &[("/two", Node::File("2".into()))]).await;
    let id = async |name: &str| on.get(&format!("/images/{name}/json")).await.1["Id"].as_str().map(str::to_owned);
    let (one, two) = (id(&first).await.unwrap(), id(&second).await.unwrap());
    assert_eq!(id(&one).await.unwrap(), one);
    let tag = async |image: &str, tag: &str| {
        on.post(&format!("/images/{image}/tag?repo={}&tag={tag}", on.name("kept"))).await
    };
    let kept = format!("{}:1", on.name("kept"));
    assert_eq!(tag(&one, "1").await.0, 201);
    assert_eq!(id(&kept).await.unwrap(), one);
    // A name moves to another image.
    assert_eq!(tag(&two, "1").await.0, 201);
    assert_eq!(id(&kept).await.unwrap(), two);
    // Asked for one repository, the engine leaves the other names out.
    let filter = escaped(&json!({"reference": [on.name("kept")]}).to_string());
    let found = on.get(&format!("/images/json?filters={filter}")).await.1;
    assert_eq!((found.as_array().unwrap().len(), texts(&found[0]["RepoTags"])), (1, vec![kept.clone()]));
    assert_eq!(on.delete(&format!("/images/{kept}")).await, (200, json!([{"Untagged": kept}])));
    refused(on.get(&format!("/images/{kept}/json")).await, 404, "No such image");
    refused(on.delete(&format!("/images/{kept}")).await, 404, "No such image");
    refused(tag(&on.name("none"), "1").await, 404, "No such image");
    assert_eq!(id(&second).await.unwrap(), two);
    // An import takes a name away and leaves the image without one, and it is
    // found by its ID.
    let named = |path: &str| format!("/images/create?fromSrc=-&repo={}&tag=1&{path}", on.name("kept"));
    assert_eq!(tag(&one, "1").await.0, 201);
    assert_eq!(on.delete(&format!("/images/{first}")).await.0, 200);
    let label = escaped("LABEL dev.hamn.build=1");
    assert_eq!(on.post(&named(&format!("changes={label}"))).await.0, 200);
    let empty = on.get(&format!("/images/{kept}/json")).await.1;
    assert_eq!((&empty["Config"]["Labels"], empty["Id"] == one), (&json!({"dev.hamn.build": "1"}), false));
    // By what else is in it, nobody takes it for one with files.
    let of_nothing = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
    assert_eq!((&empty["RootFS"]["Layers"], &empty["Comment"]), (&json!([of_nothing]), &json!("Imported from -")));
    for name in ["User", "Env", "Cmd", "Entrypoint", "Volumes"] {
        let value = &empty["Config"][name];
        assert!(value.is_null() || value == "", "{name}: {value}");
    }
    let other = on.get(&format!("/images/{one}/json")).await.1;
    assert_ne!(other["RootFS"]["Layers"], json!([of_nothing]), "{other}");
    // Asked for a label, it has those without a name too.
    let empty = empty["Id"].as_str().unwrap().to_owned();
    let labelled = async || {
        let filter = escaped(&json!({"label": ["dev.hamn.build=1"]}).to_string());
        let found = on.get(&format!("/images/json?all=true&filters={filter}")).await.1;
        found.as_array().unwrap().iter().find(|image| image["Id"] == *empty).map(|image| texts(&image["RepoTags"]))
    };
    assert_eq!(labelled().await, Some(vec![kept.clone()]));
    assert_eq!(tag(&one, "1").await.0, 201);
    assert_eq!(labelled().await, Some(Vec::new()));
    // The next import is another image, and this one stays.
    assert_eq!(on.post(&named(&format!("changes={label}"))).await.0, 200);
    assert_ne!(id(&kept).await.unwrap(), empty);
    assert_eq!(labelled().await, Some(Vec::new()));
    assert_eq!(on.delete(&format!("/images/{kept}")).await.0, 200);
    // By its ID it goes with its only name, and not with one of several.
    assert_eq!((tag(&empty, "1").await.0, tag(&empty, "2").await.0), (201, 201));
    refused(on.delete(&format!("/images/{empty}")).await, 409, "image is referenced in multiple repositories");
    assert_eq!(labelled().await.map(|names| names.len()), Some(2));
    assert_eq!(on.delete(&format!("/images/{}:2", on.name("kept"))).await.0, 200);
    assert_eq!(on.delete(&format!("/images/{empty}")).await.0, 200);
    assert_eq!(labelled().await, None);
    refused(on.delete(&format!("/images/{empty}")).await, 404, "No such image");
    refused(on.get(&format!("/images/{kept}/json")).await, 404, "No such image");
    assert_eq!(id(&one).await.unwrap(), one);
    assert_eq!(on.delete(&format!("/images/{one}")).await.0, 200);
    // The last name takes the image with it.
    let (status, said) = on.delete(&format!("/images/{second}")).await;
    assert!(status == 200 && said.as_array().unwrap().iter().any(|one| one.get("Deleted").is_some()), "{said}");
    refused(on.get(&format!("/images/{two}/json")).await, 404, "No such image");
}

/// A service, and an inner helper beside it.
async fn beside(on: &On, app: &App) -> (String, Attachment) {
    let (name, helper) = (on.name("a"), on.helper().await);
    let id = on.started(&name, app, json!({})).await;
    let host = json!({"NetworkMode": format!("container:{id}")});
    let attachment = on.role(&on.name("inner"), &helper, &["inner", &PORT.to_string()], host).await;
    (name, attachment)
}

async fn the_inner_helper_reaches_the_service(on: On) {
    let (name, mut helper) =
        beside(&on, &App { ready_after: Some(Duration::from_secs(1)), ..Default::default() }).await;
    helper.says(&frame(8, 0, b"")).await;
    helper.send(&[frame(5, 1, b""), frame(9, 0, b"")].concat()).await;
    // Both answers come, in either order.
    let (opened, ports) = (frame(6, 1, b""), frame(9, 0, &PORT.to_be_bytes()));
    while helper.out.len() < opened.len() + ports.len() {
        assert!(helper.piece().await);
    }
    assert!(
        [[&opened[..], &ports[..]].concat(), [&ports[..], &opened[..]].concat()].contains(&helper.out),
        "{:?}",
        helper.out
    );
    helper.out.clear();
    helper.send(&frame(1, 1, b"there and back")).await;
    helper.says(&frame(1, 1, b"there and back")).await;
    helper.send(&frame(3, 1, b"")).await;
    helper.says(&frame(3, 1, b"")).await;

    // The service ends with a connection open, and the helper tells it.
    helper.send(&frame(5, 2, b"")).await;
    helper.says(&frame(6, 2, b"")).await;
    helper.send(&frame(1, 2, b"x")).await;
    helper.says(&frame(1, 2, b"x")).await;
    assert_eq!(on.post(&format!("/containers/{name}/kill")).await.0, 204);
    helper.says(&frame(3, 2, b"")).await;
    // What is sent now is thrown away, and confirmed with the byte from before.
    helper.send(&frame(1, 2, &[0; 16_383])).await;
    helper.says(&frame(2, 2, &16_384u32.to_be_bytes())).await;
    helper.send(&frame(5, 3, b"")).await;
    helper.says(&frame(7, 3, &[4])).await;
    // It lives on in what was the service's network, until its input ends.
    state(&on.inspect(&on.name("inner")).await, "running", 0);
    helper.end_input().await;
    helper.rest().await;
    assert_eq!(on.post(&format!("/containers/{}/wait", on.name("inner"))).await.1["StatusCode"], 0);
}

async fn the_inner_helper_ends_at_a_breach(on: On) {
    let (_, mut helper) = beside(&on, &App { ready_after: None, ..Default::default() }).await;
    // The service listens elsewhere, so no READY comes.
    let ports = frame(9, 0, &OTHER_PORT.to_be_bytes());
    let start = Instant::now();
    loop {
        helper.send(&frame(9, 0, b"")).await;
        while helper.out.len() < 8 || helper.out.len() < 8 + helper.out[3] as usize {
            assert!(helper.piece().await);
        }
        if helper.out == ports {
            break;
        }
        assert!(helper.out == frame(9, 0, b"") && start.elapsed() < LONG, "{:?}", helper.out);
        helper.out.clear();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    helper.out.clear();
    helper.send(&frame(5, 2, b"")).await;
    helper.rest().await;
    assert_eq!(helper.out, b"");
    let said = String::from_utf8(helper.err).unwrap();
    assert!(said.starts_with("hamn-helper: ") && said.ends_with('\n') && said.lines().count() == 1, "{said:?}");
    state(&on.inspect(&on.name("inner")).await, "exited", 3);
}

async fn the_outer_helper_brings_connections(on: On) {
    let (net, image, name) = (on.name("net"), on.helper().await, on.name("a"));
    on.network(&net, &on.range(0)).await;
    let endpoint = |address: &str| json!({"EndpointsConfig": {&net: {"IPAMConfig": {"LinkLocalIPs": [address]}}}});
    let config = json!({
        "Image": image, "Cmd": ["outer", format!("169.254.100.7:{PORT}=db")], "OpenStdin": true, "StdinOnce": true,
        "HostConfig": {"NetworkMode": net}, "NetworkingConfig": endpoint("169.254.100.7"),
    });
    on.service(&on.name("outer"), &App::default(), config).await;
    let mut helper = on.attach(&on.name("outer")).await;
    on.start(&on.name("outer")).await;
    helper.says(&frame(8, 0, b"")).await;
    let app = App { connects: vec![("db".into(), b"ask".to_vec())], ..Default::default() };
    let config = json!({"HostConfig": {"NetworkMode": net, "ExtraHosts": ["db:169.254.100.7"]}, "NetworkingConfig": endpoint("169.254.100.8")});
    on.started(&name, &app, config).await;
    helper.says(&frame(5, 1, b"db")).await;
    helper.send(&frame(6, 1, b"")).await;
    helper.says(&[frame(1, 1, b"ask"), frame(3, 1, b"")].concat()).await;
    helper.send(&[frame(1, 1, b"yes"), frame(3, 1, b"")].concat()).await;
    on.wrote(&name, "db said yes").await;

    // Without a helper there is nobody at the address.
    assert_eq!(on.delete(&format!("/containers/{name}?force=1")).await.0, 204);
    helper.end_input().await;
    assert_eq!(on.post(&format!("/containers/{}/wait", on.name("outer"))).await.1["StatusCode"], 0);
    let config = json!({"HostConfig": {"NetworkMode": net, "ExtraHosts": ["db:169.254.100.7"]}, "NetworkingConfig": endpoint("169.254.100.8")});
    on.started(&name, &app, config).await;
    on.wrote(&name, "db failed").await;
}

async fn helpers_that_answer_once(on: On) {
    let image = on.helper().await;
    let (near, far) = (on.name("near"), on.name("far"));
    on.network(&near, &on.range(0)).await;
    on.network(&far, &on.range(1)).await;
    let ends = async |name: &str, mut helper: Attachment| {
        helper.rest().await;
        assert_eq!(on.post(&format!("/containers/{name}/wait")).await.1["StatusCode"], 0, "{name}");
        String::from_utf8(helper.out).unwrap()
    };
    let name = on.name("machine");
    let said = ends(&name, on.role(&name, &image, &["machine"], json!({"NetworkMode": "none"})).await).await;
    let lines: Vec<_> = said.lines().map(|line| line.split_once(' ').unwrap()).collect();
    assert!(lines.len() == 2 && lines[0].0 == "boot_id" && lines[0].1.len() == 36, "{said}");
    assert!(lines[1].0 == "mem_available_kib" && lines[1].1.parse::<u64>().unwrap() > 0, "{said}");

    let name = on.name("routes");
    let said = ends(&name, on.role(&name, &image, &["routes"], json!({"NetworkMode": "host"})).await).await;
    assert!(said.ends_with("\nend\n"));
    let routes: BTreeSet<_> = said.lines().filter_map(|line| line.strip_prefix("route ")).collect();
    for route in ["127.0.0.0/8", "172.17.0.0/16", &on.range(0), &on.range(1)] {
        assert!(routes.contains(route), "{route} in {said}");
    }

    let receiver = on.name("receive");
    let mut receives = on.role(&receiver, &image, &["receive", "9000"], json!({"NetworkMode": near})).await;
    let address = receives.line().await.strip_prefix("ready ").unwrap().to_owned();
    assert!(address.ends_with(":9000") && address.starts_with("10.201."), "{address}");
    let nobody = format!("{}:9001", address.split(':').next().unwrap());
    for (network, target, result) in
        [(&near, &address, "connected"), (&far, &address, "timeout"), (&near, &nobody, "failed")]
    {
        let name = on.name(&format!("send-{result}"));
        let said =
            ends(&name, on.role(&name, &image, &["send", target, "4000"], json!({"NetworkMode": network})).await).await;
        assert!(
            said.starts_with("ready 10.201.") && said.ends_with(&format!("\nresult {result}\n")),
            "{result}: {said}"
        );
    }
    receives.end_input().await;
    assert_eq!(on.post(&format!("/containers/{receiver}/wait")).await.1["StatusCode"], 0);

    let name = on.name("usage");
    let mut helper = on.role(&name, &image, &["send", &address, "3999"], json!({"NetworkMode": near})).await;
    helper.rest().await;
    assert_eq!(
        (on.post(&format!("/containers/{name}/wait")).await.1["StatusCode"].as_i64(), helper.out.len()),
        (Some(2), 0)
    );
}

async fn an_old_client_is_refused(on: On) {
    let oldest = on.get("/v1.44/version").await.1["MinAPIVersion"].as_str().unwrap().to_owned();
    assert_eq!(oldest, "1.44");
    refused(on.get("/v1.43/version").await, 400, "client version 1.43 is too old");
    assert_eq!(on.get("/v1.44/version").await.0, 200);
}

/// Members that the fake answers with and the real one does not, or of another
/// type. Null fits everything only in the real one.
fn differences(path: &str, fake: &Value, real: &Value, found: &mut Vec<String>) {
    match (fake, real) {
        (Value::Object(fake), Value::Object(real)) => {
            for (name, value) in fake {
                match real.get(name) {
                    Some(real) => differences(&format!("{path}.{name}"), value, real, found),
                    None => found.push(format!("{path}.{name} is not there")),
                }
            }
        }
        (Value::Array(fake), Value::Array(real)) => {
            if let (Some(fake), Some(real)) = (fake.first(), real.first()) {
                differences(&format!("{path}[0]"), fake, real, found);
            }
        }
        (fake, real) if std::mem::discriminant(fake) != std::mem::discriminant(real) => {
            found.push(format!("{path}: {fake} for {real}"));
        }
        _ => {}
    }
}
/// The same things made here and in another fake, whose every answer has to be
/// one that this engine could give.
async fn the_answers_have_the_same_members(on: On) {
    let mut both = Vec::new();
    for on in [On::fake(on.rule).await, on.clone()] {
        let (net, name) = (on.name("net"), on.name("a"));
        on.network(&net, &on.range(0)).await;
        let config = json!({
            "Image": on.helper().await, "Cmd": ["receive", "9000"], "OpenStdin": true, "Env": ["A=1"],
            "HostConfig": {
                "NetworkMode": net, "Memory": 64 << 20, "MemorySwap": 64 << 20, "NanoCpus": 500_000_000,
                "Mounts": [{"Type": "volume", "Source": on.name("v"), "Target": "/data"}],
                "RestartPolicy": {"Name": "no"},
            },
            "NetworkingConfig": {"EndpointsConfig": {net.as_str(): {"IPAMConfig": {"LinkLocalIPs": ["169.254.100.8"]}}}},
        });
        on.service(&name, &App::default(), config).await;
        let container = format!("/containers/{name}/json");
        let image = on.inspect(&name).await["Image"].as_str().unwrap().to_owned();
        let filter = escaped(&json!({"name": [name]}).to_string());
        let mut answers = vec![on.get("/version").await, on.get("/info").await, on.get(&container).await];
        answers.push(on.get(&format!("/containers/{name}/stats?stream=0&one-shot=1")).await);
        assert_eq!(answers[3].1["memory_stats"], json!({}), "it does not run");
        answers.push(on.get("/v1.49/info").await);
        on.start(&name).await;
        answers.extend([
            on.get(&container).await,
            on.get(&format!("/containers/json?filters={filter}")).await,
            on.get(&format!("/containers/{name}/stats?stream=0&one-shot=1")).await,
            on.get(&format!("/networks/{net}")).await,
            on.get(&format!("/volumes/{}", on.name("v"))).await,
            on.get(&format!("/images/{image}/json")).await,
        ]);
        both.push(answers);
    }
    let mut found = Vec::new();
    for (at, (fake, real)) in both[0].iter().zip(&both[1]).enumerate() {
        assert_eq!((fake.0, real.0), (200, 200), "{at}: {} {}", fake.1, real.1);
        differences(&at.to_string(), &fake.1, &real.1, &mut found);
    }
    assert!(found.is_empty(), "{found:#?}");
}
