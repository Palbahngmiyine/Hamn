//! What only the fake engine does: failures, being off, and telling what is
//! there. Its bytes are read here by the client that the product uses.
use super::*;
use bollard::{
    ClientVersion, Docker,
    container::LogOutput,
    models::{ContainerCreateBody, HostConfig, NetworkCreateRequest},
    query_parameters::{AttachContainerOptions, CreateContainerOptions, InspectContainerOptions, StopContainerOptions},
};
use futures_util::StreamExt;
use std::time::Instant;

/// One request and its whole answer; `Err` without one.
async fn ask(engine: &FakeEngine, method: &str, path: &str, body: Value) -> std::io::Result<(u16, Value)> {
    let mut stream = BufReader::new(TcpStream::connect(engine.address()).await?);
    let body = if body.is_null() { Vec::new() } else { body.to_string().into_bytes() };
    let headers = [("Host", "engine".into()), ("Content-Length", body.len().to_string())];
    http::send(&mut stream, &format!("{method} /v1.44{path} HTTP/1.1"), &headers, &body).await?;
    let mut answer = http::head(&mut stream).await?.ok_or(std::io::ErrorKind::UnexpectedEof)?;
    http::body(&mut stream, &mut answer, http::Body::AsTold).await?;
    let status = answer.first.split(' ').nth(1).unwrap().parse().unwrap();
    Ok((status, serde_json::from_slice(&answer.body).unwrap_or(Value::Null)))
}
async fn post(engine: &FakeEngine, path: &str) -> std::io::Result<(u16, Value)> {
    ask(engine, "POST", path, Value::Null).await
}
async fn create(engine: &FakeEngine, name: &str) -> std::io::Result<u16> {
    Ok(ask(engine, "POST", &format!("/containers/create?name={name}"), json!({"Image": "app"})).await?.0)
}
fn names(engine: &FakeEngine) -> Vec<String> {
    engine.snapshot().containers.into_keys().collect()
}
async fn within(what: &str, mut look: impl FnMut() -> bool) {
    let start = Instant::now();
    while !look() {
        assert!(start.elapsed() < Duration::from_secs(20), "never: {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn the_nth_request_fails_before_or_after_its_change() {
    let engine = FakeEngine::start().await;
    engine.fail("POST /containers/create", 2, When::Before, How::Status(500, "no space"));
    assert_eq!(create(&engine, "a").await.unwrap(), 201);
    let (status, answer) = ask(&engine, "POST", "/containers/create?name=b", json!({"Image": "app"})).await.unwrap();
    assert_eq!((status, answer), (500, json!({"message": "no space"})));
    assert_eq!(create(&engine, "c").await.unwrap(), 201);
    assert_eq!(names(&engine), ["a", "c"]);

    engine.fail("POST /containers/create", 1, When::After, How::Status(500, "late"));
    assert_eq!(create(&engine, "d").await.unwrap(), 500);
    engine.fail("POST /containers/create", 1, When::After, How::Drop);
    assert!(create(&engine, "e").await.is_err());
    engine.fail("", 2, When::Before, How::Drop);
    assert_eq!(create(&engine, "f").await.unwrap(), 201);
    assert!(create(&engine, "g").await.is_err());
    assert_eq!(names(&engine), ["a", "c", "d", "e", "f"]);

    engine.fail("GET /containers/a/json", 1, When::After, How::Answer(b"[1]".to_vec()));
    assert_eq!(ask(&engine, "GET", "/containers/a/json", Value::Null).await.unwrap(), (200, json!([1])));
    let asked = engine.requests();
    assert_eq!(asked[..2], ["POST /containers/create?name=a", "POST /containers/create?name=b"]);
    assert_eq!(asked.len(), 8);
}

#[tokio::test]
async fn a_held_request_goes_on_or_is_given_up() {
    let engine = Arc::new(FakeEngine::start().await);
    let held = |name: &'static str, when| {
        engine.fail(&format!("POST /containers/create?name={name}"), 1, when, How::Hold);
        let engine = engine.clone();
        tokio::spawn(async move { create(&engine, name).await })
    };
    let (before, after) = (held("before", When::Before), held("after", When::After));
    within("both are asked", || engine.requests().len() == 2 && names(&engine) == ["after"]).await;
    assert!(!before.is_finished() && !after.is_finished());
    engine.release();
    assert_eq!((before.await.unwrap().unwrap(), after.await.unwrap().unwrap()), (201, 201));
    assert_eq!(names(&engine), ["after", "before"]);

    // Its client leaves, so what was held before its change never happens.
    let given_up = held("given-up", When::Before);
    within("it is asked", || engine.requests().len() == 3).await;
    given_up.abort();
    let _ = given_up.await;
    within("the connection is over", || engine.core.released.receiver_count() == 0).await;
    engine.release();
    assert_eq!(create(&engine, "last").await.unwrap(), 201);
    assert_eq!(names(&engine), ["after", "before", "last"]);
}

/// The container has its turn before the connection when a timer of its own is
/// due as well, as on a computer that is busy.
#[tokio::test]
async fn a_connection_that_is_cut_tells_no_end() {
    let engine = FakeEngine::start().await;
    engine.app(App { ready_after: Some(Duration::from_millis(50)), ..App::default() });
    create(&engine, "killed").await.unwrap();
    post(&engine, "/containers/killed/start").await.unwrap();
    let mut waiting = BufReader::new(TcpStream::connect(engine.address()).await.unwrap());
    http::send(&mut waiting, "POST /containers/killed/wait HTTP/1.1", &[], b"").await.unwrap();
    http::head(&mut waiting).await.unwrap().unwrap();
    // Both timers are due when this has ended, that of the test first.
    tokio::spawn(async { std::thread::sleep(Duration::from_millis(100)) });
    tokio::time::sleep(Duration::from_millis(5)).await;
    engine.off(true);
    assert!(waiting.read_u8().await.is_err());
}

#[tokio::test]
async fn an_engine_that_is_off_refuses_and_comes_back_at_its_address() {
    let engine = FakeEngine::start().await;
    let bridge = async || ask(&engine, "GET", "/networks/bridge", Value::Null).await.unwrap().1["Id"].clone();
    let state = async |name: &str| {
        ask(&engine, "GET", &format!("/containers/{name}/json"), Value::Null).await.unwrap().1["State"].clone()
    };
    let first = bridge().await;
    for (kill, running, code) in [(false, true, 0), (true, false, 137)] {
        let name = if kill { "killed" } else { "kept" };
        assert_eq!(create(&engine, name).await.unwrap(), 201);
        assert_eq!(post(&engine, &format!("/containers/{name}/start")).await.unwrap().0, 204);
        let waiting = {
            let path = format!("/containers/{name}/wait");
            let mut stream = BufReader::new(TcpStream::connect(engine.address()).await.unwrap());
            http::send(&mut stream, &format!("POST {path} HTTP/1.1"), &[], b"").await.unwrap();
            assert!(http::head(&mut stream).await.unwrap().unwrap().first.contains("200"));
            stream
        };
        engine.off(kill);
        let mut waiting = waiting;
        assert!(waiting.read_u8().await.is_err(), "cut without an answer");
        for _ in 0..3 {
            assert_eq!(post(&engine, "/x").await.unwrap_err().kind(), std::io::ErrorKind::ConnectionRefused);
        }
        within("its container", || engine.snapshot().containers[name].0 == running).await;
        engine.on();
        let state = state(name).await;
        assert_eq!((&state["Running"], &state["ExitCode"]), (&json!(running), &json!(code)), "{name}");
    }
    assert_ne!(bridge().await, first);
}

#[tokio::test]
async fn everything_that_is_there_is_told() {
    let engine = FakeEngine::start().await;
    let body =
        json!({"Image": "app", "HostConfig": {"Mounts": [{"Type": "volume", "Source": "data", "Target": "/data"}]}});
    ask(&engine, "POST", "/containers/create?name=a", body).await.unwrap();
    let (_, network) = ask(&engine, "POST", "/networks/create", json!({"Name": "net"})).await.unwrap();
    let mut expected = Snapshot {
        containers: [("a".into(), (false, vec![]))].into(),
        networks: [("net".into(), network["Id"].as_str().unwrap().into())].into(),
        volumes: [("data".into(), vec![])].into(),
        tags: vec!["app:latest".into()],
    };
    assert_eq!(engine.snapshot(), expected);
    for start in ["start 1", "start 2"] {
        assert_eq!(post(&engine, "/containers/a/start").await.unwrap().0, 204);
        expected.containers.get_mut("a").unwrap().1.push(start.into());
        expected.volumes.get_mut("data").unwrap().push(start.into());
        assert_eq!(post(&engine, "/containers/a/stop?t=5").await.unwrap().0, 204);
    }
    assert_eq!(engine.snapshot(), expected);
    assert_eq!(ask(&engine, "PATCH", "/swarm", Value::Null).await.unwrap().0, 501);
}

#[tokio::test]
async fn what_a_test_sets_is_answered() {
    let engine = FakeEngine::start().await;
    engine.info("NCPU", json!(1));
    engine.info("MemoryLimit", json!(false));
    engine.version("Arch", json!("amd64"));
    let info = ask(&engine, "GET", "/info", Value::Null).await.unwrap().1;
    assert_eq!((&info["NCPU"], &info["MemoryLimit"]), (&json!(1), &json!(false)));
    assert_eq!(ask(&engine, "GET", "/version", Value::Null).await.unwrap().1["Arch"], "amd64");
    let create = async |name: &str, host: Value| {
        ask(&engine, "POST", &format!("/containers/create?name={name}"), json!({"Image": "app", "HostConfig": host}))
            .await
            .unwrap()
    };
    assert_eq!(create("a", json!({"NanoCpus": 1_500_000_000})).await.0, 400);
    let (status, made) = create("b", json!({"Memory": 64 << 20})).await;
    assert_eq!((status, made["Warnings"].as_array().unwrap().len()), (201, 1));

    let helper = engine.helper();
    engine.says("machine", "boot_id x\n", Some(1));
    ask(&engine, "POST", "/containers/create?name=c", json!({"Image": helper, "Cmd": ["machine"]})).await.unwrap();
    post(&engine, "/containers/c/start").await.unwrap();
    within("its end", || !engine.snapshot().containers["c"].0).await;
    let ended = ask(&engine, "GET", "/containers/c/json", Value::Null).await.unwrap().1;
    assert_eq!(ended["State"]["ExitCode"], 1);
}

/// The product's client takes the answers for those of an engine.
#[tokio::test]
async fn bollard_understands_it() {
    let engine = FakeEngine::start().await;
    engine.app(App { prints: b"hello".to_vec(), exits_after: Some((Duration::ZERO, 4)), ..Default::default() });
    let version = ClientVersion { major_version: 1, minor_version: 44 };
    let docker = Docker::connect_with_http(&format!("tcp://{}", engine.address()), 20, &version).unwrap();
    docker.version().await.unwrap();
    assert_eq!(docker.info().await.unwrap().ncpu, Some(2));
    let network = NetworkCreateRequest { name: "net".into(), ..Default::default() };
    let network = docker.create_network(network).await.unwrap().id;
    let body = ContainerCreateBody {
        image: Some("app".into()),
        host_config: Some(HostConfig { network_mode: Some("net".into()), ..Default::default() }),
        ..Default::default()
    };
    let options = CreateContainerOptions { name: Some("a".into()), ..Default::default() };
    let made = docker.create_container(Some(options), body).await.unwrap();
    let options = AttachContainerOptions { stream: true, stdout: true, stderr: true, ..Default::default() };
    let attached = docker.attach_container("a", Some(options)).await.unwrap();
    docker.start_container("a", None).await.unwrap();
    let said: Vec<_> = attached.output.map(|piece| piece.unwrap()).collect().await;
    assert!(matches!(&said[..], [LogOutput::StdOut { message }] if message.as_ref() == b"hello"), "{said:?}");
    let error = docker.stop_container("a", None::<StopContainerOptions>).await;
    within("its end", || !engine.snapshot().containers["a"].0).await;
    let seen = docker.inspect_container("a", None::<InspectContainerOptions>).await.unwrap();
    assert_eq!(seen.id, Some(made.id), "{error:?}");
    assert_eq!(seen.state.unwrap().exit_code, Some(4));
    let networks = seen.network_settings.unwrap().networks.unwrap();
    assert_eq!(networks["net"].network_id.as_deref(), Some(network.as_str()));
    let missing = docker.inspect_container("b", None::<InspectContainerOptions>).await.unwrap_err();
    assert!(
        matches!(missing, bollard::errors::Error::DockerResponseServerError { status_code: 404, .. }),
        "{missing:?}"
    );
}
