//! The engine against answers of a few lines. What a real one does is in
//! `engine_live.rs`.
use super::{
    transport::small::{http, serve},
    *,
};
use crate::service::wsl::tests::Installed;
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const VERSION: &str = r#"{"Version":"29.1.3","ApiVersion":"1.52","MinAPIVersion":"1.44","Os":"linux","Arch":"arm64"}"#;
const INFO: &str = r#"{"ID":"5e1f","MemoryLimit":true,"SwapLimit":true,"CpuCfsPeriod":true,"CpuCfsQuota":true,
    "OSType":"linux","Architecture":"aarch64","NCPU":2,"MemTotal":3040645120}"#;

/// `METHOD path?query` without the version, and the body.
type Requests = Arc<Mutex<Vec<(String, String)>>>;

/// An engine that answers with status and body, and what it was asked.
async fn engine(answer: impl Fn(&str) -> (u16, String) + Clone + Send + Sync + 'static) -> (Engine, Requests) {
    let requests = Requests::default();
    let seen = requests.clone();
    let reach = serve(move |asked, mut stream| {
        let request = asked.head.lines().next().unwrap().replace(" HTTP/1.1", "");
        assert!(request.contains(&format!(" {}/", transport::PREFIX)) != (request == "GET /version"), "{request}");
        let request = request.replace(transport::PREFIX, "");
        let (status, body) = answer(&request);
        seen.lock().unwrap().push((request, String::from_utf8(asked.body).unwrap()));
        async move { stream.write_all(http(status, &body).as_bytes()).await.unwrap() }
    })
    .await;
    (Engine::new(reach).unwrap(), requests)
}
async fn always(status: u16, body: &str) -> Engine {
    let body = body.to_owned();
    engine(move |_| (status, body.clone())).await.0
}
fn changed(answer: &str, field: &str, value: Value) -> String {
    let mut answer: Value = serde_json::from_str(answer).unwrap();
    answer[field] = value;
    answer.to_string()
}

#[tokio::test]
async fn a_fault_says_what_may_have_happened() {
    let refusal = |status| async move { always(status, r#"{"message":"because\u001b[2J of this"}"#).await };
    // 404 is an answer to a question, and the wish of whoever removes.
    let missing = refusal(404).await;
    assert!(missing.container("a").await.unwrap().is_none());
    assert!(missing.network("a").await.unwrap().is_none());
    assert!(missing.volume("a").await.unwrap().is_none());
    assert!(missing.image("a").await.unwrap().is_none());
    assert_eq!(missing.used_bytes("a").await, Ok(None));
    assert_eq!(missing.stop("a", Duration::ZERO).await, Ok(()));
    assert_eq!(missing.remove("a").await, Ok(()));
    assert_eq!(missing.remove_network("a").await, Ok(()));
    assert_eq!(missing.remove_volume("a").await, Ok(()));
    assert_eq!(missing.untag("a:b").await, Ok(()));
    for fault in [
        missing.start("a").await.unwrap_err(),
        missing.create("a", ContainerCreateBody::default()).await.unwrap_err(),
        missing.wait("a").await.unwrap_err(),
        missing.attach("a", true).await.err().unwrap(),
        missing.link_target("a", "/b").await.unwrap_err(),
    ] {
        assert!(matches!(fault, Fault::Missing(_)), "{fault:?}");
        assert_eq!(fault.failure("do it").code, "notFound");
    }
    for status in [400, 403, 409, 500, 503] {
        let engine = refusal(status).await;
        let place = engine.reach.to_string();
        for fault in [
            engine.start("a").await.unwrap_err(),
            engine.container("a").await.unwrap_err(),
            engine.remove("a").await.unwrap_err(),
        ] {
            let Fault::Refused { status: said, ref message } = fault else { panic!("{fault:?}") };
            assert_eq!(said, status);
            assert!(message.contains("because [2J of this"), "{message:?}");
            let failure = fault.failure("start the service");
            assert_eq!(failure.code, "operationFailed");
            assert!(failure.message.contains("start the service") && failure.message.contains(&place), "{failure:?}");
        }
    }
    let going = always(409, r#"{"message":"removal of container a is already in progress"}"#).await;
    assert_eq!(going.remove("a").await, Ok(()));
    let unchanged = always(304, "").await;
    assert_eq!(unchanged.start("a").await, Ok(()));
    assert_eq!(unchanged.stop("a", Duration::ZERO).await, Ok(()));
}

#[tokio::test]
async fn no_connection_is_not_an_unknown_end() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let engine = Engine::new(Reach::Tcp(free)).unwrap();
    for fault in [
        engine.describe().await.unwrap_err(),
        engine.start("a").await.unwrap_err(),
        engine.attach("a", false).await.err().unwrap(),
        engine.wait("a").await.unwrap_err(),
        engine.archive("a", "/", 1).await.unwrap_err(),
    ] {
        assert!(matches!(fault, Fault::Unreached(_)), "{fault:?}");
        let failure = fault.failure("do it");
        assert!(failure.code == "dockerUnreachable" && failure.message.contains(&free.to_string()), "{failure:?}");
    }

    let gone = Engine::new(serve(|_, stream| async move { drop(stream) }).await).unwrap();
    let changed = gone.start("a").await.unwrap_err();
    assert!(matches!(changed, Fault::Unknown(_)), "{changed:?}");
    assert_eq!(changed.failure("do it").code, "outcomeUnknown");
    // A question has no outcome that could be unknown.
    for fault in [gone.container("a").await.unwrap_err(), gone.wait("a").await.unwrap_err()] {
        assert!(matches!(fault, Fault::Unanswered(_)), "{fault:?}");
        let failure = fault.failure("ask it");
        assert!(failure.code == "operationFailed" && failure.message.starts_with("cannot ask it: "), "{failure:?}");
    }
}

/// `docker()` is for `helper_image`, whose failures `crate::docker` words.
#[tokio::test]
async fn the_rest_of_hamn_knows_an_unreached_engine_too() {
    let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
    let error = Engine::new(Reach::Tcp(free)).unwrap().docker().list_networks(None).await.unwrap_err();
    assert!(crate::docker::unreached(&error).unwrap().contains("refused"), "{error:?}");
    let gone = Engine::new(serve(|_, stream| async move { drop(stream) }).await).unwrap();
    let error = gone.docker().list_networks(None).await.unwrap_err();
    assert_eq!(crate::docker::unreached(&error), None);
}

/// The time is that of all attempts together.
#[tokio::test]
async fn an_engine_that_answers_too_late_does_not_listen_in_time() {
    let late = serve(|_, mut stream| async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let _ = stream.write_all(http(200, VERSION).as_bytes()).await;
    });
    let engine = Engine::new(late.await).unwrap();
    let begun = std::time::Instant::now();
    let answer = engine.listens(Duration::from_secs(1)).await;
    assert!(matches!(&answer, Err(Fault::Unknown(text)) if text.contains("within 1 s")), "{answer:?}");
    assert!(begun.elapsed() < Duration::from_secs(3), "{:?}", begun.elapsed());
}

/// Before the head and in the middle of the body.
#[tokio::test]
async fn a_silent_engine_is_given_up() {
    for start in ["", "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{"] {
        let silent = serve(move |_, mut stream| async move {
            stream.write_all(start.as_bytes()).await.unwrap();
            let _ = stream.read(&mut [0]).await;
        });
        let mut engine = Engine::new(silent.await).unwrap();
        let short = Duration::from_millis(50);
        engine.patience = Patience { answer: short, kill: short, archive: short };
        for fault in [
            engine.container("a").await.unwrap_err(),
            engine.describe().await.unwrap_err(),
            engine.archive("a", "/", 9).await.unwrap_err(),
        ] {
            assert!(matches!(&fault, Fault::Unanswered(text) if text.contains("did not answer")), "{fault:?}");
        }
        let mut faults = vec![engine.create("a", ContainerCreateBody::default()).await.unwrap_err()];
        if start.is_empty() {
            faults.push(engine.stop("a", Duration::ZERO).await.unwrap_err());
        }
        for fault in faults {
            assert!(matches!(&fault, Fault::Unknown(text) if text.contains("did not answer")), "{fault:?}");
        }
    }
}

/// The parser would quote the value that it did not expect.
#[tokio::test]
async fn an_unreadable_answer_is_not_repeated() {
    let odd = always(200, r#"{"Id":"a","Config":{"Env":"PASSWORD=hunter2"},"Warnings":"hunter2"}"#).await;
    for engine in [&odd, &always(200, "hunter2").await, &always(200, "").await, &always(200, "{}").await] {
        let fault = engine.container("a").await.unwrap_err();
        assert!(matches!(&fault, Fault::Broken(text) if !text.contains("hunter2")), "{fault:?}");
        assert_eq!(fault.failure("look").code, "invalidResponse");
    }
    // It said yes to a change, whatever else it said.
    let fault = odd.create("a", ContainerCreateBody::default()).await.unwrap_err();
    assert!(matches!(&fault, Fault::Unknown(text) if !text.contains("hunter2")), "{fault:?}");
    let large = always(200, &" ".repeat(transport::ANSWER_MAX + 1)).await;
    assert!(matches!(large.volume("a").await, Err(Fault::Broken(_))));
    assert!(matches!(large.create_volume("a", HashMap::new()).await, Err(Fault::Unknown(_))));
}

#[tokio::test]
async fn an_engine_is_described_or_refused() {
    let ask = |version: String, info: String| async move {
        let (engine, _) = engine(move |request| match request {
            "GET /version" => (200, version.clone()),
            "GET /info" => (200, info.clone()),
            other => panic!("{other}"),
        })
        .await;
        engine.describe().await
    };
    let described = ask(VERSION.into(), INFO.into()).await.unwrap();
    assert_eq!((described.id.as_str(), described.total_memory_bytes), ("5e1f", 3_040_645_120));
    assert_eq!((described.version.version.as_str(), described.info.abilities.cpus), ("29.1.3", 2));

    for (field, value, words) in [
        ("ApiVersion", json!("1.43"), "1.43"),
        ("ApiVersion", json!("1.9"), "1.9"),
        ("MinAPIVersion", json!("1.45"), "1.45"),
        ("Os", json!("windows"), "windows"),
        ("Arch", json!("riscv64"), "riscv64"),
    ] {
        match ask(changed(VERSION, field, value), INFO.into()).await {
            Err(Fault::Refused { status: 400, message }) => assert!(message.contains(words), "{message}"),
            other => panic!("{field}: {other:?}"),
        }
    }
    let old = changed(&changed(VERSION, "MinAPIVersion", Value::Null), "ApiVersion", json!("1.43"));
    assert!(matches!(ask(old, INFO.into()).await, Err(Fault::Refused { .. })));
    for version in
        ["{}".into(), changed(VERSION, "ApiVersion", Value::Null), changed(VERSION, "ApiVersion", json!("new"))]
    {
        assert!(matches!(ask(version, INFO.into()).await, Err(Fault::Broken(_))));
    }
    for info in [
        "[]".into(),
        changed(INFO, "ID", Value::Null),
        changed(INFO, "ID", json!("")),
        changed(INFO, "MemTotal", json!(0)),
    ] {
        assert!(matches!(ask(VERSION.into(), info).await, Err(Fault::Broken(_))));
    }
}

fn frame(stream: u8, bytes: &[u8]) -> Vec<u8> {
    [&[stream, 0, 0, 0], &(bytes.len() as u32).to_be_bytes()[..], bytes].concat()
}
/// `room`: the size of the buffer that the reader has.
async fn read(stream: &[u8], apart: bool, room: usize) -> (Vec<u8>, io::Result<()>, String) {
    let (mut frames, errors) = Frames::new(stream, apart);
    let (mut all, mut buffer) = (Vec::new(), vec![0; room]);
    let end = loop {
        match frames.read(&mut buffer).await {
            Ok(0) => break Ok(()),
            Ok(count) => all.extend_from_slice(&buffer[..count]),
            Err(error) => break Err(error),
        }
    };
    let errors = errors.borrow().clone();
    (all, end, errors)
}

#[tokio::test]
async fn output_is_what_is_in_the_frames() {
    let long = vec![b'x'; 70_000];
    let stream =
        [frame(1, b"one "), frame(2, b"why\x1b[1m\n"), frame(1, b""), frame(2, b""), frame(1, &long), frame(2, b"end")]
            .concat();
    for room in [1, 7, 8192, 100_000] {
        let (output, end, errors) = read(&stream, true, room).await;
        assert!(end.is_ok() && output == [b"one ", &long[..]].concat(), "{room}");
        assert_eq!(errors, "why[1m\nend");
        let (output, end, errors) = read(&stream, false, room).await;
        assert!(end.is_ok() && output == [b"one why\x1b[1m\n", &long[..], b"end"].concat(), "{room}");
        assert_eq!(errors, "");
    }
    // Whatever a helper writes there, it costs only so much.
    let (output, end, errors) = read(&[frame(2, &long), frame(1, b"ok")].concat(), true, 64).await;
    assert!(end.is_ok() && output == b"ok" && errors.len() == ERRORS_MAX);
}

/// The end between two frames is one; everywhere else something is missing.
#[tokio::test]
async fn output_that_breaks_off_is_an_error() {
    let frames = [frame(1, b"abc"), frame(2, b"de"), frame(1, b"")];
    let stream = frames.concat();
    let whole = [0, frames[0].len(), frames[0].len() + frames[1].len(), stream.len()];
    for apart in [false, true] {
        for cut in 0..=stream.len() {
            let (output, end, _) = read(&stream[..cut], apart, 64).await;
            assert!(if apart { b"abc".starts_with(&output) } else { b"abcde".starts_with(&output) });
            let kind = end.err().map(|error| error.kind());
            assert_eq!(kind, (!whole.contains(&cut)).then_some(io::ErrorKind::UnexpectedEof), "{cut}");
        }
    }
    for odd in [[0, 0, 0, 0, 0, 0, 0, 1], [3, 0, 0, 0, 0, 0, 0, 1], [1, 0, 1, 0, 0, 0, 0, 1], *b"any text"] {
        let (output, end, _) = read(&[frame(1, b"abc"), odd.to_vec(), vec![b'!']].concat(), true, 64).await;
        assert_eq!((output.as_slice(), end.unwrap_err().kind()), (&b"abc"[..], io::ErrorKind::InvalidData));
    }
}

#[tokio::test]
async fn an_attachment_flows_both_ways() {
    let heads = Arc::new(Mutex::new(String::new()));
    let seen = heads.clone();
    let reach = serve(move |asked, mut stream| {
        *seen.lock().unwrap() = asked.head;
        async move {
            let head = "HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n";
            stream.write_all(&[head.as_bytes(), &frame(1, b"ready ")].concat()).await.unwrap();
            let mut input = Vec::new();
            stream.read_to_end(&mut input).await.unwrap();
            stream.write_all(&[frame(2, b"bye"), frame(1, &input)].concat()).await.unwrap();
        }
    })
    .await;
    let mut attached = Engine::new(reach).unwrap().attach("a", true).await.unwrap();
    assert!(
        heads.lock().unwrap().starts_with("POST /v1.44/containers/a/attach?stream=1&stdin=true&stdout=1&stderr=1 ")
    );
    attached.input.write_all(b"question").await.unwrap();
    attached.input.shutdown().await.unwrap();
    let mut output = String::new();
    attached.output.read_to_string(&mut output).await.unwrap();
    assert_eq!((output.as_str(), attached.errors.borrow().as_str()), ("ready question", "bye"));
}

/// What a real engine says of a container (29.1.3), without what is not used.
fn inspected() -> Value {
    json!({"Id": "c1", "Name": "/hamn-x-web-1", "Image": "sha256:ab",
        "State": {"Status": "exited", "Running": false, "Paused": false, "Restarting": false, "OOMKilled": true,
            "Dead": false, "Pid": 0, "ExitCode": 137, "Error": "why", "StartedAt": "0001-01-01T00:00:00Z"},
        "HostConfig": {"NetworkMode": "hamn-x-web", "RestartPolicy": {"Name": "no", "MaximumRetryCount": 0},
            "Memory": 536870912, "MemorySwap": 536870912, "NanoCpus": 0, "ExtraHosts": ["db:169.254.100.1"]},
        "Mounts": [{"Type": "volume", "Name": "v", "Source": "/var/lib/docker/volumes/v/_data", "Destination": "/data",
            "Driver": "local", "Mode": "z", "RW": true, "Propagation": ""},
            {"Type": "bind", "Source": "/etc", "Destination": "/x", "Mode": "", "RW": true, "Propagation": "rprivate"}],
        "Config": {"User": "1000:1000", "Labels": {"b": "2", "a": "1"}, "Volumes": {"/data": {}}},
        "NetworkSettings": {"Networks": {"hamn-x-web": {
            "IPAMConfig": {"LinkLocalIPs": ["169.254.100.1"]}, "NetworkID": "", "Gateway": ""}}}})
}

#[tokio::test]
async fn a_container_is_read_as_the_engine_has_it() {
    let read = |body: Value| async move { always(200, &body.to_string()).await.container("c1").await };
    let container = read(inspected()).await.unwrap().unwrap();
    assert_eq!(
        (container.id.as_str(), container.name.as_str(), container.image_id.as_str()),
        ("c1", "hamn-x-web-1", "sha256:ab")
    );
    assert!(!container.running && container.out_of_memory && !container.restarts);
    assert_eq!((container.exit_code, container.error.as_str(), container.user.as_str()), (137, "why", "1000:1000"));
    assert_eq!(
        (container.limits.memory, container.limits.memory_swap, container.limits.nano_cpus),
        (536870912, 536870912, 0)
    );
    assert_eq!(container.networks["hamn-x-web"], (String::new(), vec![Ipv4Addr::new(169, 254, 100, 1)]));
    assert_eq!(
        (container.network_mode.as_str(), container.extra_hosts),
        ("hamn-x-web", vec!["db:169.254.100.1".to_owned()])
    );
    assert_eq!(container.volumes, [("v".to_owned(), "/data".to_owned())]);
    assert_eq!(container.labels.into_iter().collect::<Vec<_>>(), [("a".into(), "1".into()), ("b".into(), "2".into())]);

    for state in ["Running", "Paused", "Restarting"] {
        let mut body = inspected();
        body["State"][state] = json!(true);
        assert!(read(body).await.unwrap().unwrap().running, "{state}");
    }
    for (policy, restarts) in
        [(json!({"Name": ""}), false), (json!({"Name": "always"}), true), (json!({"Name": "on-failure"}), true)]
    {
        let mut body = inspected();
        body["HostConfig"]["RestartPolicy"] = policy;
        assert_eq!(read(body).await.unwrap().unwrap().restarts, restarts);
    }
    // Nothing is guessed about whether it runs.
    for part in ["Id", "State", "HostConfig", "Config"] {
        let mut body = inspected();
        body[part] = Value::Null;
        assert!(matches!(read(body).await, Err(Fault::Broken(_))), "{part}");
    }
}

#[tokio::test]
async fn a_container_that_goes_while_they_are_listed_is_left_out() {
    let (engine, requests) = engine(|request| match request {
        "GET /containers/c1/json" => (200, inspected().to_string()),
        "GET /containers/c2/json" => (404, r#"{"message":"No such container: c2"}"#.into()),
        list => {
            assert!(
                list.starts_with("GET /containers/json?all=true")
                    && list.contains("%7B%22label%22%3A%5B%22a%3D1%22%5D%7D"),
                "{list}"
            );
            (200, json!([{"Id": "c2"}, {"Id": "c1"}]).to_string())
        }
    })
    .await;
    let found = engine.containers("a=1").await.unwrap();
    assert_eq!(found.iter().map(|container| container.id.as_str()).collect::<Vec<_>>(), ["c1"]);
    assert_eq!(requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn nobody_is_asked_for_an_empty_name() {
    let (engine, requests) = engine(|request| panic!("{request}")).await;
    assert!(engine.container("").await.unwrap().is_none());
    assert!(engine.network("").await.unwrap().is_none());
    assert!(engine.volume("").await.unwrap().is_none());
    assert!(engine.image("").await.unwrap().is_none());
    assert!(requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn only_a_tag_is_untagged() {
    let (engine, requests) = engine(|_| (200, "[]".into())).await;
    let digest = "f".repeat(64);
    for name in [
        "",
        "web",
        &digest,
        &format!("sha256:{digest}"),
        &format!("web@sha256:{digest}"),
        "localhost:5000/web",
        ":1",
        "web:",
    ] {
        assert!(matches!(engine.untag(name).await, Err(Fault::Broken(_))), "{name}");
        assert!(matches!(engine.tag("sha256:ab", name).await, Err(Fault::Broken(_))), "{name}");
    }
    assert!(requests.lock().unwrap().is_empty());
    engine.untag("localhost:5000/web:1").await.unwrap();
    engine.tag("sha256:ab", "localhost:5000/web:1").await.unwrap();
    let requests = requests.lock().unwrap();
    assert_eq!(requests[0].0, "DELETE /images/localhost:5000/web:1");
    assert_eq!(requests[1].0, "POST /images/sha256:ab/tag?repo=localhost%3A5000%2Fweb&tag=1");
}

#[tokio::test]
async fn changes_are_asked_for_as_a_whole() {
    let (engine, requests) = engine(|request| match request.split_once('?').map_or(request, |(path, _)| path) {
        "POST /containers/create" => (201, json!({"Id": "c1", "Warnings": ["w"]}).to_string()),
        "POST /volumes/create" => (
            201,
            json!({"Name": "v", "Driver": "local", "Mountpoint": "/", "Labels": {"a": "old"},
            "Scope": "local", "Options": null})
            .to_string(),
        ),
        "POST /networks/create" => (201, json!({"Id": "n1", "Warning": ""}).to_string()),
        _ => (200, "{}".into()),
    })
    .await;
    assert_eq!(engine.create("web", ContainerCreateBody::default()).await, Ok(("c1".into(), vec!["w".into()])));
    assert_eq!(engine.create_volume("v", HashMap::from([("a".into(), "new".into())])).await.unwrap()["a"], "old");
    assert_eq!(
        engine.create_network(NetworkCreateRequest { name: "n".into(), ..Default::default() }).await.unwrap(),
        "n1"
    );
    engine.stop("web", Duration::from_secs(10)).await.unwrap();
    engine.remove("web").await.unwrap();
    engine.update("web", &Limits { memory: 5, memory_swap: 5, nano_cpus: Some(7) }).await.unwrap();
    engine.update("web", &Limits { memory: 5, memory_swap: 5, nano_cpus: None }).await.unwrap();
    engine.connect("n1", "web", &[Ipv4Addr::new(169, 254, 100, 1)]).await.unwrap();
    engine.connect("n1", "web", &[]).await.unwrap();
    engine.put_archive("web", "/data", b"tar".to_vec(), true).await.unwrap();
    engine.put_archive("web", "/", b"tar".to_vec(), false).await.unwrap();
    let requests = requests.lock().unwrap();
    let request =
        |n: usize| (requests[n].0.as_str(), serde_json::from_str::<Value>(&requests[n].1).unwrap_or_default());
    assert!(request(0).0.contains("name=web"));
    assert_eq!(request(1).1, json!({"Name": "v", "Labels": {"a": "new"}}));
    assert_eq!(request(3).0, "POST /containers/web/stop?t=10");
    assert!(request(4).0.contains("v=true") && request(4).0.contains("force=true"));
    // Raising the memory alone is refused, and only an update ends restarts.
    let policy = json!({"Name": "no"});
    assert_eq!(request(5).1, json!({"Memory": 5, "MemorySwap": 5, "NanoCpus": 7, "RestartPolicy": policy}));
    assert_eq!(request(6).1, json!({"Memory": 5, "MemorySwap": 5, "RestartPolicy": policy}));
    let addresses = json!({"IPAMConfig": {"LinkLocalIPs": ["169.254.100.1"]}});
    assert_eq!(request(7), ("POST /networks/n1/connect", json!({"Container": "web", "EndpointConfig": addresses})));
    assert_eq!(request(8).1, json!({"Container": "web", "EndpointConfig": {}}));
    assert_eq!(requests[9], ("PUT /containers/web/archive?path=%2Fdata&copyUIDGID=true".into(), "tar".into()));
    assert_eq!(requests[10].0, "PUT /containers/web/archive?path=%2F");
}

#[tokio::test]
async fn a_wait_ends_with_the_container_and_not_with_the_engine() {
    for (answer, ended) in [
        (r#"{"StatusCode":0}"#, true),
        (r#"{"StatusCode":137}"#, true),
        (r#"{"StatusCode":0,"Error":null}"#, true),
        (r#"{"StatusCode":1,"Error":{"Message":"no"}}"#, false),
        (r#"{"StatusCode":-1,"Error":{"Message":"no"}}"#, false),
        ("", false),
    ] {
        let end = always(200, answer).await.wait("a").await;
        assert!(if ended { end.is_ok() } else { matches!(end, Err(Fault::Unanswered(_))) }, "{answer}: {end:?}");
    }
}

#[tokio::test]
async fn memory_in_use_is_without_the_page_cache() {
    for (memory, used) in [
        (json!({"usage": 1000, "stats": {"active_file": 200, "inactive_file": 300, "anon": 400}}), Some(500)),
        (
            json!({"usage": 1000, "stats": {"total_active_file": 1, "total_inactive_file": 2, "active_file": 7}}),
            Some(997),
        ),
        (json!({"usage": 1, "stats": {"active_file": 2}}), Some(0)),
        (json!({"usage": 1, "stats": {"active_file": u64::MAX, "inactive_file": u64::MAX}}), Some(0)),
        // It does not run.
        (json!({}), None),
    ] {
        let engine = always(200, &json!({"memory_stats": memory}).to_string()).await;
        assert_eq!(engine.used_bytes("a").await, Ok(used), "{memory}");
    }
}

#[tokio::test]
async fn an_archive_is_cut_at_the_cap() {
    let engine = always(200, &"t".repeat(5000)).await;
    for (cap, count) in [(0, 0), (1, 1), (4999, 4999), (5000, 5000), (9000, 5000)] {
        assert_eq!(engine.archive("a", "/data", cap).await.unwrap().len(), count);
    }
}

#[test]
fn a_record_leads_only_to_an_engine_of_this_computer() {
    let place = |place: Place| Engines::default().engine(&place).map(|engine| engine.reach.to_string());
    let wsl = |socket: &str| Place::Wsl { distribution: "Ubuntu".into(), socket: socket.into() };
    assert_eq!(place(Place::Unix("/run/docker.sock".into())).unwrap(), "the Docker Engine at unix:///run/docker.sock");
    assert_eq!(
        place(Place::Pipe("docker_engine".into())).unwrap(),
        "the Docker Engine at npipe:////./pipe/docker_engine"
    );
    assert!(place(wsl("/run/docker.sock")).unwrap().contains("Ubuntu"));
    let instead = Engines { instead: Some(([127, 0, 0, 1], 9).into()), ..Engines::default() };
    assert_eq!(
        instead.engine(&Place::Unix("/run/docker.sock".into())).unwrap().reach.to_string(),
        "the Docker Engine at 127.0.0.1:9"
    );
    for bad in [
        Place::Unix("docker.sock".into()),
        Place::Unix("/a\n".into()),
        Place::Pipe("../UNC/server/pipe/a".into()),
        wsl(""),
    ] {
        assert_eq!(place(bad.clone()).unwrap_err().code, "recordInvalid");
        assert_eq!(instead.engine(&bad).err().unwrap().code, "recordInvalid", "the fake engine is behind the check");
    }
}

#[tokio::test]
async fn only_a_distribution_can_be_off() {
    let engines = Engines::default();
    assert!(!engines.is_off(&Place::Unix("/run/docker.sock".into())).await.unwrap());
    assert!(!engines.is_off(&Place::Pipe("docker_engine".into())).await.unwrap());
    let wsl = Place::Wsl { distribution: "Ubuntu".into(), socket: "/run/docker.sock".into() };
    let (installed, windows) = Installed::new(&[("Ubuntu", 2)]);
    let engines = Engines { windows, ..Engines::default() };
    assert!(engines.is_off(&wsl).await.unwrap());
    installed.turn("Ubuntu", true);
    assert!(!engines.is_off(&wsl).await.unwrap());
}
