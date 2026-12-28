use super::super::helper_kit::fixture;
use super::*;
use std::collections::BTreeMap;
use std::io::Read;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

const REPOSITORY: &str = "hamn-helper/0123456789abcdef";

fn image(architecture: Architecture) -> HelperImage {
    HelperImage::new(architecture, &fixture::program(architecture))
}

/// Path, mode and content of everything in a tar of plain files of root.
fn unpacked(bytes: &[u8]) -> BTreeMap<String, (u32, Vec<u8>)> {
    let mut files = BTreeMap::new();
    for entry in tar::Archive::new(bytes).entries().unwrap() {
        let mut entry = entry.unwrap();
        let header = entry.header();
        assert_eq!(header.entry_type(), tar::EntryType::Regular);
        let owner = (header.uid().unwrap(), header.gid().unwrap(), header.mtime().unwrap());
        assert_eq!(owner, (0, 0, 0));
        let (path, mode) = (entry.path().unwrap().to_str().unwrap().to_owned(), header.mode().unwrap());
        let mut content = Vec::new();
        entry.read_to_end(&mut content).unwrap();
        assert!(files.insert(path.clone(), (mode, content)).is_none(), "{path} twice");
    }
    files
}

fn parsed(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap()
}

/// The content that an OCI descriptor names, which must be as it says.
fn described<'a>(files: &'a BTreeMap<String, (u32, Vec<u8>)>, descriptor: &Value) -> &'a [u8] {
    let digest = descriptor["digest"].as_str().unwrap().strip_prefix("sha256:").unwrap();
    let content = &files[&format!("blobs/sha256/{digest}")].1;
    assert_eq!(fixture::sha256(content), digest);
    assert_eq!(descriptor["size"], content.len());
    content
}

/// Reads the tar as the two kinds of engine do, each by its own entry.
#[test]
fn both_formats_in_the_tar_lead_to_the_program() {
    for architecture in Architecture::ALL {
        let (image, name) = (image(architecture), architecture.name());
        let files = unpacked(&image.tar(REPOSITORY));
        assert_eq!(files.len(), 6);
        assert_eq!(parsed(&files["oci-layout"].1), json!({"imageLayoutVersion": "1.0.0"}));
        let tagged = format!("{REPOSITORY}:{}", image.tag());

        // The containerd store: the ID is the digest of the manifest.
        let index = parsed(&files["index.json"].1);
        assert_eq!(index["manifests"].as_array().unwrap().len(), 1);
        let entry = &index["manifests"][0];
        assert_eq!(entry["platform"], json!({"architecture": name, "os": "linux"}));
        assert_eq!(entry["annotations"]["io.containerd.image.name"], format!("docker.io/{tagged}"));
        assert_eq!(entry["annotations"]["org.opencontainers.image.ref.name"], image.tag());
        assert_eq!(entry["digest"], image.ids()[0]);
        let manifest = parsed(described(&files, entry));
        assert_eq!(manifest["mediaType"], entry["mediaType"]);

        // The older store: the ID is the digest of the configuration.
        let older = parsed(&files["manifest.json"].1);
        assert_eq!(older.as_array().unwrap().len(), 1);
        assert_eq!(older[0]["RepoTags"], json!([tagged]));
        let config = &files[older[0]["Config"].as_str().unwrap()].1;
        assert_eq!(format!("sha256:{}", fixture::sha256(config)), image.ids()[1]);
        assert_eq!(config, described(&files, &manifest["config"]));

        let layer = described(&files, &manifest["layers"][0]);
        assert_eq!(manifest["layers"].as_array().unwrap().len(), 1);
        assert_eq!(layer, files[older[0]["Layers"][0].as_str().unwrap()].1);
        let config = parsed(config);
        assert_eq!(config["architecture"], name);
        assert_eq!(config["os"], "linux");
        // Not root, and no shell or variable that a run could pick up.
        assert_eq!(config["config"], json!({"Entrypoint": ["/hamn-helper"], "User": "65532:65532"}));
        assert_eq!(config["rootfs"]["diff_ids"], json!([format!("sha256:{}", fixture::sha256(layer))]));
        let program = (0o555, fixture::program(architecture));
        assert_eq!(unpacked(layer), BTreeMap::from([("hamn-helper".to_owned(), program)]));
    }
}

#[test]
fn a_name_without_a_slash_is_one_of_the_library() {
    let image = image(Architecture::Arm64);
    let files = unpacked(&image.tar("hamn-helper"));
    let index = parsed(&files["index.json"].1);
    assert_eq!(
        index["manifests"][0]["annotations"]["io.containerd.image.name"],
        format!("docker.io/library/hamn-helper:{}", image.tag())
    );
    assert_eq!(parsed(&files["manifest.json"].1)[0]["RepoTags"], json!([format!("hamn-helper:{}", image.tag())]));
}

#[test]
fn equal_programs_give_equal_images_and_others_do_not() {
    let program = fixture::program(Architecture::Arm64);
    let first = HelperImage::new(Architecture::Arm64, &program);
    let same = HelperImage::new(Architecture::Arm64, &program);
    assert_eq!(first.tar(REPOSITORY), same.tar(REPOSITORY));
    assert_eq!((first.ids(), first.tag()), (same.ids(), same.tag()));

    let mut changed = program;
    *changed.last_mut().unwrap() ^= 1;
    let changed = HelperImage::new(Architecture::Arm64, &changed);
    let amd64 = image(Architecture::Amd64);
    for other in [&changed, &amd64] {
        assert_ne!(first.tag(), other.tag());
        assert!(first.ids().iter().all(|id| !other.ids().contains(id)));
    }
}

/// Requirement 13.4: a digest that does not match is refused, and so is the
/// absence of the kit.
#[test]
fn only_an_intact_kit_gives_an_image() {
    let manifest = fixture::manifest();
    let programs = Architecture::ALL.map(fixture::program);
    let from = |manifest: &str, amd64: &[u8], arm64: &[u8], architecture| {
        from_kit(Some(&Kit { manifest: manifest.as_bytes(), programs: [amd64, arm64] }), architecture)
    };
    for architecture in Architecture::ALL {
        let whole = from(&manifest, &programs[0], &programs[1], architecture).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(whole.ids(), image(architecture).ids());
        assert!(from_kit(None, architecture).err().unwrap().contains("without the connection helper"));
        let cut = &manifest[..manifest.len() - 1];
        assert!(from(cut, &programs[0], &programs[1], architecture).err().unwrap().contains("damaged"));
    }
    for change in [
        |bytes: &mut Vec<u8>| *bytes.last_mut().unwrap() ^= 1,
        |bytes: &mut Vec<u8>| bytes.truncate(bytes.len() - 1),
        |bytes: &mut Vec<u8>| bytes.push(0),
        |bytes: &mut Vec<u8>| bytes.clear(),
    ] {
        let mut arm64 = programs[1].clone();
        change(&mut arm64);
        let error = from(&manifest, &programs[0], &arm64, Architecture::Arm64).err().unwrap();
        assert!(error.contains("damaged") && error.contains("reinstall Hamn"), "{error}");
    }
    let swapped = from(&manifest, &programs[1], &programs[0], Architecture::Arm64);
    assert!(swapped.err().unwrap().contains("does not match its manifest"));
    // A build without a kit, as this one is unless it was given one.
    #[cfg(not(helper_kit))]
    assert_eq!(embedded(Architecture::Arm64).err().unwrap().code, "helperUnavailable");
    #[cfg(helper_kit)]
    for architecture in Architecture::ALL {
        assert!(embedded(architecture).is_ok());
    }
}

#[test]
fn engines_name_the_architectures_in_two_ways() {
    for name in ["amd64", "x86_64"] {
        assert_eq!(architecture(name), Some(Architecture::Amd64));
    }
    for name in ["arm64", "aarch64"] {
        assert_eq!(architecture(name), Some(Architecture::Arm64));
    }
    for name in ["", "arm", "386", "riscv64", "AMD64"] {
        assert_eq!(architecture(name), None, "{name}");
    }
}

/// An engine that knows images by ID, and does as told with what it is given.
#[derive(Default)]
struct Engine {
    /// ID and names.
    images: BTreeMap<String, Vec<String>>,
    /// What a load leaves behind.
    after_load: Option<(String, Vec<String>)>,
    /// Sent instead of a success of the load.
    load_error: Option<&'static str>,
    goes_before_it_is_named: bool,
    /// Status of every inspection, when not by the images.
    inspect_status: Option<u16>,
    requests: Vec<String>,
    loaded: Vec<u8>,
}

/// Serves ENGINE on a port of its own until the test ends, one request per
/// connection. Returns a client of it.
async fn serve(engine: Arc<Mutex<Engine>>) -> Docker {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("tcp://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(stream);
            let (mut head, mut size, mut chunked) = (String::new(), 0, false);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).await.unwrap();
                if line.trim().is_empty() {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    size = value.trim().parse().unwrap();
                }
                chunked |= lower.starts_with("transfer-encoding:");
                head.push_str(&line);
            }
            assert!(!chunked, "the image is sent with its length");
            let mut body = vec![0; size];
            reader.read_exact(&mut body).await.unwrap();
            let request = head.lines().next().unwrap().strip_suffix(" HTTP/1.1").unwrap().to_owned();
            let (status, answer) = engine.lock().unwrap().answer(&request, body);
            let reply = format!(
                "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
            reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    });
    crate::docker::connect(&endpoint).unwrap()
}

impl Engine {
    fn answer(&mut self, request: &str, body: Vec<u8>) -> (u16, String) {
        self.requests.push(request.to_owned());
        let missing = (404, json!({"message": "No such image"}).to_string());
        let (method, target) = request.split_once(' ').unwrap();
        // bollard puts the API version in front.
        let target = &target[target.find("/images/").unwrap() + "/images/".len()..];
        if method == "GET" {
            if let Some(status) = self.inspect_status {
                return (status, json!({"message": "no"}).to_string());
            }
            let id = target.strip_suffix("/json").unwrap();
            let image = self.images.get(id);
            return image.map_or(missing, |names| (200, json!({"Id": id, "RepoTags": names}).to_string()));
        }
        assert_eq!(method, "POST");
        if target.starts_with("load") {
            self.loaded = body;
            if let Some(error) = self.load_error {
                return (200, json!({"errorDetail": {"message": error}, "error": error}).to_string());
            }
            self.images.extend(self.after_load.take());
            return (200, json!({"stream": "Loaded image"}).to_string());
        }
        let (id, query) = target.split_once("/tag?").unwrap();
        if self.goes_before_it_is_named {
            self.images.remove(id);
        }
        let value = |key: &str| {
            let pair = query.split('&').find_map(|pair| pair.strip_prefix(key)?.strip_prefix('='));
            pair.unwrap().replace("%2F", "/")
        };
        match self.images.get_mut(id) {
            Some(names) => {
                names.push(format!("{}:{}", value("repo"), value("tag")));
                (201, String::new())
            }
            None => missing,
        }
    }

    fn count(&self, what: &str) -> usize {
        self.requests.iter().filter(|request| request.contains(what)).count()
    }
}

/// The containerd store (0) and the older one (1).
#[tokio::test]
async fn an_image_is_loaded_once_and_known_by_the_id_of_either_store() {
    for store in 0..2 {
        let image = image(Architecture::Arm64);
        let (id, name) = (image.ids()[store].clone(), format!("{REPOSITORY}:{}", image.tag()));
        let engine =
            Arc::new(Mutex::new(Engine { after_load: Some((id.clone(), vec![name.clone()])), ..Default::default() }));
        let docker = serve(engine.clone()).await;
        assert_eq!(image.ensure(&docker, REPOSITORY).await.unwrap(), id);
        assert_eq!(engine.lock().unwrap().loaded, image.tar(REPOSITORY));
        assert_eq!(image.ensure(&docker, REPOSITORY).await.unwrap(), id);
        assert_eq!(engine.lock().unwrap().count("/images/load"), 1);
        assert_eq!(engine.lock().unwrap().count("/tag?"), 0);

        // There, but without its name.
        engine.lock().unwrap().images.insert(id.clone(), vec!["another/name:1".into()]);
        assert_eq!(image.ensure(&docker, REPOSITORY).await.unwrap(), id);
        assert_eq!(engine.lock().unwrap().count("/images/load"), 1);
        assert_eq!(engine.lock().unwrap().images[&id], ["another/name:1".to_owned(), name]);
    }
}

/// Another home can take the last name of the image away between the look at it and
/// the name that this home gives it.
#[tokio::test]
async fn an_image_that_goes_before_it_has_its_name_is_loaded() {
    let image = image(Architecture::Arm64);
    let (id, name) = (image.ids()[0].clone(), format!("{REPOSITORY}:{}", image.tag()));
    let engine = Arc::new(Mutex::new(Engine {
        images: [(id.clone(), vec!["another/name:1".to_owned()])].into(),
        goes_before_it_is_named: true,
        after_load: Some((id.clone(), vec![name])),
        ..Default::default()
    }));
    assert_eq!(image.ensure(&serve(engine.clone()).await, REPOSITORY).await.unwrap(), id);
    let engine = engine.lock().unwrap();
    assert_eq!((engine.count("/tag?"), engine.count("/images/load")), (1, 1));
}

/// What is loaded under the right name but with other content is not used.
#[tokio::test]
async fn another_image_or_a_failed_engine_gives_no_id() {
    let image = image(Architecture::Arm64);
    let other = (format!("sha256:{}", "0".repeat(64)), vec![format!("{REPOSITORY}:{}", image.tag())]);
    for (engine, code, loads) in [
        (Engine { after_load: Some(other), ..Default::default() }, "engineError", 1),
        (Engine { load_error: Some("no space left on device"), ..Default::default() }, "outcomeUnknown", 1),
        (Engine { inspect_status: Some(500), ..Default::default() }, "engineError", 0),
        (Engine { inspect_status: Some(403), ..Default::default() }, "permissionDenied", 0),
    ] {
        let engine = Arc::new(Mutex::new(engine));
        let failure = image.ensure(&serve(engine.clone()).await, REPOSITORY).await.unwrap_err();
        assert_eq!(failure.code, code, "{}", failure.message);
        assert_eq!(engine.lock().unwrap().count("/images/load"), loads);
        if code == "outcomeUnknown" {
            assert!(failure.message.contains("no space left on device"), "{}", failure.message);
        }
    }
}

/// A client of an engine that gives these answers, one per connection, and
/// has gone before the client reads the last of them.
async fn leaves_after(answers: Vec<(u16, &'static str)>) -> Docker {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let docker = crate::docker::connect(&format!("tcp://{}", listener.local_addr().unwrap())).unwrap();
    if answers.is_empty() {
        return docker; // the listener is dropped here
    }
    tokio::spawn(async move {
        let (mut listener, count) = (Some(listener), answers.len());
        for (index, (status, body)) in answers.into_iter().enumerate() {
            let mut reader = BufReader::new(listener.as_ref().unwrap().accept().await.unwrap().0);
            let (mut line, mut size) = (String::new(), 0);
            while reader.read_line(&mut line).await.unwrap() > 2 {
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    size = value.trim().parse().unwrap();
                }
                line.clear();
            }
            reader.read_exact(&mut vec![0; size]).await.unwrap();
            if index + 1 == count {
                listener = None;
            }
            let length = body.len();
            let reply = format!(
                "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
            );
            reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    });
    docker
}

/// An engine that stops at each step: what was never sent did not happen, and
/// what was accepted may have.
#[tokio::test]
async fn an_engine_that_is_gone_is_unreachable_until_the_image_was_sent() {
    let image = image(Architecture::Arm64);
    let missing = (404, r#"{"message":"No such image"}"#);
    let found: &'static str = json!({"Id": image.ids()[0], "RepoTags": []}).to_string().leak();
    for (step, answers, code) in [
        ("before the first request", vec![], "dockerUnreachable"),
        ("before the load", vec![missing, missing], "dockerUnreachable"),
        ("before the name", vec![(200, found)], "dockerUnreachable"),
        ("after the load", vec![missing, missing, (200, r#"{"stream":"Loaded image"}"#)], "outcomeUnknown"),
    ] {
        let failure = image.ensure(&leaves_after(answers).await, REPOSITORY).await.unwrap_err();
        assert_eq!(failure.code, code, "{step}: {}", failure.message);
        if code == "dockerUnreachable" {
            // The operating system's reason, not only "client error".
            let reason = failure.message.strip_prefix("cannot reach the Docker Engine: ").expect(step);
            assert!(reason.contains("os error"), "{step}: {reason}");
        } else {
            assert!(failure.message.starts_with("mutation accepted; "), "{step}: {}", failure.message);
        }
    }
}

/// The IDs above against those that a real engine gives, which no other test
/// here settles. `HAMN_HELPER_TEST_ENGINE` is its endpoint, and
/// `HAMN_HELPER_TEST_PROGRAM` a helper for its architecture. It removes the
/// one image and the one container that it makes.
#[tokio::test]
#[ignore = "run with a Docker Engine by hand: it loads an image into it and removes it again"]
async fn a_real_engine_gives_the_computed_id() {
    use bollard::{
        models::{ContainerCreateBody, HostConfig},
        query_parameters::{ListImagesOptions, LogsOptions, WaitContainerOptions},
    };
    let variable = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("{name} is not set"));
    let docker = crate::docker::connect(&variable("HAMN_HELPER_TEST_ENGINE")).unwrap();
    let docker = docker.negotiate_version().await.unwrap();
    let info = docker.info().await.unwrap();
    let architecture = architecture(info.architecture.as_deref().unwrap()).unwrap();
    let program = std::fs::read(variable("HAMN_HELPER_TEST_PROGRAM")).unwrap();
    check_program(architecture, &program).unwrap();
    // Bytes after the program, so that the image is not one in use.
    let image = HelperImage::new(architecture, &[&program[..], &std::process::id().to_be_bytes()].concat());
    let repository = "hamn-helper-test/image";
    let name = format!("{repository}:{}", image.tag());
    let listed = async || {
        let options = ListImagesOptions { all: true, ..Default::default() };
        let mut ids: Vec<String> =
            docker.list_images(Some(options)).await.unwrap().into_iter().map(|image| image.id).collect();
        ids.sort();
        ids
    };
    let before = listed().await;

    let id = image.ensure(&docker, repository).await.unwrap();
    let store = info.driver_status.unwrap_or_default().concat().concat().contains("containerd");
    println!("driver {:?}, containerd store {store}, id {id}", info.driver);
    assert_eq!(id, image.ids()[usize::from(!store)]);
    assert_eq!(docker.inspect_image(&name).await.unwrap().id.unwrap(), id);
    let with_it = listed().await;
    assert_eq!(with_it.len(), before.len() + 1);
    assert_eq!(image.ensure(&docker, repository).await.unwrap(), id);
    assert_eq!(listed().await, with_it, "loaded twice");

    // The program in it runs, started by the ID and without a network.
    let container = ContainerCreateBody {
        image: Some(id.clone()),
        cmd: Some(vec!["machine".into()]),
        host_config: Some(HostConfig { network_mode: Some("none".into()), ..Default::default() }),
        ..Default::default()
    };
    let container = docker.create_container(None, container).await.unwrap().id;
    docker.start_container(&container, None).await.unwrap();
    let ended = docker.wait_container(&container, None::<WaitContainerOptions>).try_collect::<Vec<_>>().await;
    let options = LogsOptions { stdout: true, stderr: true, ..Default::default() };
    let said = docker.logs(&container, Some(options)).try_collect::<Vec<_>>().await;
    docker.remove_container(&container, None).await.unwrap();
    let said: String = said.unwrap().iter().map(ToString::to_string).collect();
    println!("{ended:?}\n{said}");
    assert_eq!(ended.unwrap()[0].status_code, 0);
    assert!(said.starts_with("boot_id ") && said.contains("\nmem_available_kib "));

    docker.remove_image(&name, None::<bollard::query_parameters::RemoveImageOptions>, None).await.unwrap();
    assert_eq!(listed().await, before);
}
