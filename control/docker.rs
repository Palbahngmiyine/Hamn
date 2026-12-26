use crate::model::{Failure, Request, Result};
use bollard::{Docker, query_parameters::*};
use futures_util::TryStreamExt;
use serde_json::{Value, json};

/// The code for a failed read, or for a failure before a mutation was sent.
/// `engineError` is a 5xx answer: the daemon was reached and failed, for
/// example on a storage error. `dockerUnavailable` is everything that is not
/// a classified Engine answer, in particular a daemon that cannot be reached.
pub(crate) fn failure(error: bollard::errors::Error) -> Failure {
    let code = match &error {
        bollard::errors::Error::DockerResponseServerError {
            status_code: 401, ..
        } => "authenticationFailed",
        bollard::errors::Error::DockerResponseServerError {
            status_code: 403, ..
        } => "permissionDenied",
        bollard::errors::Error::DockerResponseServerError {
            status_code: 404, ..
        } => "notFound",
        bollard::errors::Error::DockerResponseServerError {
            status_code: 409, ..
        } => "conflict",
        bollard::errors::Error::DockerResponseServerError {
            status_code: 500..=599,
            ..
        } => "engineError",
        _ => "dockerUnavailable",
    };
    Failure::new(code, error)
}

pub(crate) fn mutation_failure(error: bollard::errors::Error) -> Failure {
    if matches!(
        &error,
        bollard::errors::Error::DockerResponseServerError {
            status_code: 400..=499,
            ..
        }
    ) {
        failure(error)
    } else {
        Failure::new("outcomeUnknown", error)
    }
}

pub(crate) fn confirmation_failure(error: bollard::errors::Error) -> Failure {
    Failure::new(
        "outcomeUnknown",
        format!("mutation accepted; final state could not be read: {error}"),
    )
}

fn value<T: serde::Serialize>(data: T) -> Result<Value> {
    serde_json::to_value(data).map_err(|e| Failure::new("invalidResponse", e))
}

/// The `State` members a container mutation reports, under the Engine's names.
const CONFIRMED_STATE: [&str; 10] = [
    "Status",
    "Running",
    "Paused",
    "Restarting",
    "OOMKilled",
    "Dead",
    "ExitCode",
    "Error",
    "StartedAt",
    "FinishedAt",
];

/// Reads back the container a mutation was accepted for and reports its
/// identity and run state: `{"Id","Name","State"}`. A failed read is an unknown
/// outcome, not a success. The rest of the inspection is left out on purpose:
/// the caller asked for a mutation, and `Config.Env`, labels, mounts and
/// health-check output can hold secrets that a logged response would publish.
async fn confirmed(docker: &Docker, id: &str) -> Result<Value> {
    let inspected = value(
        docker
            .inspect_container(id, None)
            .await
            .map_err(confirmation_failure)?,
    )?;
    let state: serde_json::Map<String, Value> = CONFIRMED_STATE
        .iter()
        .filter_map(|key| Some(((*key).to_owned(), inspected["State"].get(*key)?.clone())))
        .collect();
    Ok(json!({"Id": id, "Name": inspected["Name"], "State": state}))
}

/// A client for `endpoint`: a Docker host URI (`unix://`, `npipe://` on
/// Windows, `tcp://`), or an absolute Unix socket path, which means
/// `unix://` (`docker_context` passes its private socket that way). Every
/// request has a 30-second deadline.
pub(crate) fn connect(endpoint: &str) -> std::result::Result<Docker, bollard::errors::Error> {
    let host = if endpoint.starts_with('/') {
        format!("unix://{endpoint}")
    } else {
        endpoint.to_owned()
    };
    Ok(Docker::connect_with_host(&host)?.with_timeout(std::time::Duration::from_secs(30)))
}

/// Whether an Engine that cannot be connected to is reported as
/// `dockerUnreachable` naming the endpoint (Requirements 4.2, 5.7). macOS
/// keeps `dockerUnavailable`, its code before the platform layer
/// (Requirement 2).
const NAME_UNREACHABLE_ENDPOINT: bool = !cfg!(target_os = "macos");

/// The failure of a request to the Engine at `endpoint`. With
/// `name_unreachable_endpoint`, an `error` that means the Engine was not
/// reached is `dockerUnreachable` with `endpoint` as given in its message: a
/// missing Unix socket, or a refused or failed transport connection, after
/// which the request was never sent (so a mutation is not `outcomeUnknown`).
/// A timeout is never `dockerUnreachable`, on the first `/version` request
/// included: it cannot tell an absent Engine from a stalled one. That holds
/// for the client's 30-second deadline and for an operating system connect
/// that timed out first (`timed_out`), both what dropped packets give. Every
/// other error, a timeout included, is `otherwise(error)`, so a read keeps
/// `dockerUnavailable` and a mutation keeps `outcomeUnknown`.
fn classify(
    endpoint: &str,
    name_unreachable_endpoint: bool,
    error: bollard::errors::Error,
    otherwise: fn(bollard::errors::Error) -> Failure,
) -> Failure {
    match unreached(&error) {
        Some(cause) if name_unreachable_endpoint => Failure::new(
            "dockerUnreachable",
            format!("cannot reach the Docker Engine at {endpoint}: {cause}"),
        ),
        _ => otherwise(error),
    }
}

/// Why the Engine was not reached, so that the request was never sent; `None`
/// for every other error (see `classify`).
pub(crate) fn unreached(error: &bollard::errors::Error) -> Option<String> {
    let unreached = match error {
        bollard::errors::Error::SocketNotFoundError(_) => true,
        bollard::errors::Error::HyperLegacyError { err } => err.is_connect() && !timed_out(error),
        // The transport of services, which macOS has in tests only.
        #[cfg(any(not(target_os = "macos"), test))]
        bollard::errors::Error::IOError { .. } => crate::service::transport::unreached(error).is_some(),
        _ => false,
    };
    unreached.then(|| root_cause(error))
}

/// A client for `endpoint` (as `connect`) that has negotiated the API version
/// with the Engine; a failure is classified as a read.
async fn reach(endpoint: &str, name_unreachable_endpoint: bool) -> Result<Docker> {
    let failure = |error| classify(endpoint, name_unreachable_endpoint, error, failure);
    connect(endpoint)
        .map_err(failure)?
        .negotiate_version()
        .await
        .map_err(failure)
}

/// Read one profile's forwarded Docker socket for `vm access`. Version negotiation
/// and the four concurrent GETs share a five-second budget. Dropping this future
/// cancels the reads. Return only resource identities and container state; raw
/// metadata and daemon error messages can contain credentials. A failed list
/// is null with a code in errors, unlike an empty list. Negotiation failure
/// returns only errors.engine.
#[cfg(any(target_os = "macos", all(test, unix)))]
pub(crate) async fn inventory(endpoint: &str) -> Value {
    use tokio::time::{Duration, Instant, timeout_at};

    async fn read<T>(
        deadline: Instant,
        request: impl Future<Output = std::result::Result<T, bollard::errors::Error>>,
        select: impl FnOnce(T) -> Vec<Value>,
    ) -> std::result::Result<Vec<Value>, String> {
        match timeout_at(deadline, request).await {
            Ok(Ok(rows)) => Ok(select(rows)),
            Ok(Err(error)) => Err(failure(error).code),
            Err(_) => Err("timeout".into()),
        }
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    let docker = match timeout_at(deadline, reach(endpoint, false)).await {
        Ok(Ok(docker)) => docker,
        Ok(Err(error)) => return json!({"errors":{"engine":error.code}}),
        Err(_) => return json!({"errors":{"engine":"timeout"}}),
    };
    let all = ListContainersOptions { all: true, ..Default::default() };
    let (containers, images, volumes, networks) = tokio::join!(
        read(deadline, docker.list_containers(Some(all)), |rows| {
            rows.into_iter().map(|c| json!({
                "id":c.id, "names":c.names, "image":c.image, "state":c.state
            })).collect()
        }),
        read(deadline, docker.list_images(None::<ListImagesOptions>), |rows| {
            rows.into_iter()
                .map(|i| json!({"id":i.id, "tags":i.repo_tags}))
                .collect()
        }),
        read(deadline, docker.list_volumes(None::<ListVolumesOptions>), |response| {
            response.volumes.unwrap_or_default().into_iter()
                .map(|v| json!({"name":v.name}))
                .collect()
        }),
        read(deadline, docker.list_networks(None), |rows| {
            rows.into_iter().map(|n| json!({"id":n.id, "name":n.name})).collect()
        }),
    );
    let mut result = json!({"errors":{}});
    for (kind, list) in [
        ("containers", containers),
        ("images", images),
        ("volumes", volumes),
        ("networks", networks),
    ] {
        result[kind] = match list {
            Ok(rows) => Value::Array(rows),
            Err(code) => {
                result["errors"][kind] = code.into();
                Value::Null
            }
        };
    }
    result
}

/// Whether an error in `error`'s source chain, `error` included, is an I/O
/// error of kind `TimedOut`, such as a TCP connect's `ETIMEDOUT`.
fn timed_out(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
        {
            return true;
        }
        cause = error.source();
    }
    false
}

/// The innermost error of `error`'s source chain, such as the operating
/// system's "Connection refused" under the HTTP client's "client error".
fn root_cause(error: &(dyn std::error::Error + 'static)) -> String {
    let mut cause = error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

pub async fn execute(
    request: &Request,
    endpoint: &str,
    events: Option<&crate::stream::Events>,
) -> Result<Value> {
    run(request, endpoint, events, NAME_UNREACHABLE_ENDPOINT).await
}

/// `execute`, with the platform's choice of how an unreached Engine is
/// reported passed in so that both choices are testable on any OS.
async fn run(
    request: &Request,
    endpoint: &str,
    events: Option<&crate::stream::Events>,
    name_unreachable_endpoint: bool,
) -> Result<Value> {
    // These shadow the functions of the same names, which they fall back to,
    // so every request below reports an unreached Engine the same way.
    // `confirmation_failure` stays as it is: the mutation was already accepted.
    let failure = |error| classify(endpoint, name_unreachable_endpoint, error, failure);
    let mutation_failure =
        |error| classify(endpoint, name_unreachable_endpoint, error, mutation_failure);
    let docker = reach(endpoint, name_unreachable_endpoint).await?;
    match request.operation().as_str() {
        "docker containers list" => {
            return value(
                docker
                    .list_containers(Some(ListContainersOptions {
                        all: true,
                        ..Default::default()
                    }))
                    .await
                    .map_err(failure)?,
            );
        }
        "docker images list" => {
            return value(
                docker
                    .list_images(None::<ListImagesOptions>)
                    .await
                    .map_err(failure)?,
            );
        }
        "docker volumes list" => {
            return value(
                docker
                    .list_volumes(None::<ListVolumesOptions>)
                    .await
                    .map_err(failure)?
                    .volumes
                    .unwrap_or_default(),
            );
        }
        "docker networks list" => {
            return value(
                docker
                    .list_networks(None::<ListNetworksOptions>)
                    .await
                    .map_err(failure)?,
            );
        }
        _ => {}
    }
    let name = request
        .name
        .as_deref()
        .ok_or_else(|| Failure::new("invalidRequest", "--name required"))?;
    let inspected = docker
        .inspect_container(name, None)
        .await
        .map_err(failure)?;
    // Resolve mutable names to an immutable container ID before acting.
    let id = inspected
        .id
        .as_deref()
        .ok_or_else(|| Failure::new("invalidResponse", "container ID missing"))?;
    match request.words.last().map(String::as_str) {
        Some("inspect") => value(&inspected),
        Some("logs") => {
            let options = LogsOptions {
                follow: request.follow,
                stdout: true,
                stderr: true,
                timestamps: true,
                tail: request.tail.to_string(),
                ..Default::default()
            };
            let mut logs = docker.logs(id, Some(options));
            let mut lines = Vec::new();
            let mut bytes = 0;
            let mut stream = crate::stream::TextStream::default();
            while let Some(line) = logs.try_next().await.map_err(failure)? {
                let text = line.into_bytes();
                bytes += text.len();
                if !request.follow && bytes > 1024 * 1024 {
                    return Err(Failure::new(
                        "responseTooLarge",
                        "log response exceeds 1 MiB; reduce --tail",
                    ));
                }
                if let Some(events) = events {
                    stream.feed(&text, events).await?;
                } else {
                    lines.push(String::from_utf8_lossy(&text).into_owned());
                }
            }
            if let Some(events) = events {
                stream.finish(events).await?;
                return Ok(json!({"ended":true}));
            }
            Ok(json!({"lines":lines}))
        }
        Some("stats") => {
            let stats = docker
                .stats(
                    id,
                    Some(StatsOptions {
                        stream: false,
                        one_shot: true,
                    }),
                )
                .try_next()
                .await
                .map_err(failure)?;
            value(stats)
        }
        Some("start") => {
            docker
                .start_container(id, None)
                .await
                .map_err(mutation_failure)?;
            confirmed(&docker, id).await
        }
        Some("stop") => {
            docker
                .stop_container(
                    id,
                    Some(StopContainerOptions {
                        t: Some(10),
                        ..Default::default()
                    }),
                )
                .await
                .map_err(mutation_failure)?;
            confirmed(&docker, id).await
        }
        Some("restart") => {
            docker
                .restart_container(
                    id,
                    Some(RestartContainerOptions {
                        t: Some(10),
                        ..Default::default()
                    }),
                )
                .await
                .map_err(mutation_failure)?;
            confirmed(&docker, id).await
        }
        Some("delete") => {
            docker
                .remove_container(
                    id,
                    Some(RemoveContainerOptions {
                        force: false,
                        v: false,
                        link: false,
                    }),
                )
                .await
                .map_err(mutation_failure)?;
            Ok(json!({"deleted":true,"id":id}))
        }
        _ => Err(Failure::new(
            "invalidRequest",
            "unsupported Docker operation",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{connect, failure};

    fn refusal(endpoint: &str) -> String {
        match connect(endpoint).map_err(failure) {
            Ok(_) => panic!("{endpoint} connected"),
            Err(failure) => {
                assert_eq!(failure.code, "dockerUnavailable", "{endpoint}");
                failure.message
            }
        }
    }

    /// A new directory of this test alone, removed when dropped (also on
    /// panic). Under `/tmp`, as `docker_context` uses, so the path is
    /// absolute ASCII whatever `TMPDIR` holds.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new() -> Self {
            for attempt in 0u32.. {
                let path = std::path::PathBuf::from(format!("/tmp/hamn-docker-connect-{}-{attempt}", std::process::id()));
                match std::fs::create_dir(&path) {
                    // Only a directory this call created is owned and removed.
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("{}: {error}", path.display()),
                }
            }
            unreachable!()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inventory_keeps_only_identities_and_separates_empty_from_failed_reads() {
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        use tokio::time::{Duration, timeout};

        for partial in [false, true] {
            let scratch = Scratch::new();
            let path = scratch.0.join("inventory.sock");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let serve = async {
                // One negotiation, then the four lists in any order.
                for index in 0..5 {
                    let (stream, _) = listener.accept().await.unwrap();
                    let mut reader = BufReader::new(stream);
                    let mut request = String::new();
                    while reader.read_line(&mut request).await.unwrap() > 2 {}
                    let mut words = request.split_whitespace();
                    assert_eq!(words.next(), Some("GET"));
                    let target = words.next().unwrap();
                    let (route, query) = target.split_once('?').unwrap_or((target, ""));
                    assert_eq!(index == 0, route.ends_with("/version"));
                    let (status, body) = match route {
                        p if p.ends_with("/version") => (200, json!({"ApiVersion":"1.47"})),
                        p if p.ends_with("/containers/json") => {
                            assert!(query.split('&').any(|arg| arg == "all=true"), "{target}");
                            (200, json!([{"Id":"c", "Names":["/web"], "Image":"app", "State":"exited",
                                "Command":"private", "Labels":{"key":"private"}}]))
                        }
                        p if p.ends_with("/images/json") && partial => (403, json!({"message":"private"})),
                        p if p.ends_with("/images/json") => (200, json!([{
                            "Id":"i", "ParentId":"", "RepoTags":["app:v1"], "RepoDigests":[],
                            "Created":0, "Size":1, "SharedSize":0, "Containers":1, "Labels":{"key":"private"}
                        }])),
                        p if p.ends_with("/volumes") && partial => (200, json!({"Volumes":null})),
                        p if p.ends_with("/volumes") => (200, json!({"Volumes":[{
                            "Name":"data", "Driver":"local", "Scope":"local", "Mountpoint":"/private",
                            "Labels":{}, "Options":{"key":"private"}
                        }]})),
                        p if p.ends_with("/networks") => (200, json!([{
                            "Name":"bridge", "Id":"n", "Labels":{"key":"private"}
                        }])),
                        _ => panic!("unexpected request: {target}"),
                    };
                    let body = body.to_string();
                    let reply = format!(
                        "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
                }
            };
            let endpoint = format!("unix://{}", path.display());
            let (result, served) = tokio::join!(
                super::inventory(&endpoint),
                timeout(Duration::from_secs(6), serve)
            );
            served.expect("expected one version and four list requests");
            let mut expected = json!({
                "containers":[{"id":"c", "names":["/web"], "image":"app", "state":"exited"}],
                "images":[{"id":"i", "tags":["app:v1"]}],
                "volumes":[{"name":"data"}],
                "networks":[{"id":"n", "name":"bridge"}],
                "errors":{}
            });
            if partial {
                expected["images"] = json!(null);
                expected["volumes"] = json!([]);
                expected["errors"] = json!({"images":"permissionDenied"});
            }
            assert_eq!(result, expected);
        }
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn inventory_bounds_engine_negotiation_and_omits_endpoint_errors() {
        let scratch = Scratch::new();
        let path = scratch.0.join("silent.sock");
        let endpoint = format!("unix://{}", path.display());
        assert_eq!(
            super::inventory(&endpoint).await,
            serde_json::json!({"errors":{"engine":"dockerUnavailable"}})
        );
        let _listener = tokio::net::UnixListener::bind(&path).unwrap();
        let start = tokio::time::Instant::now();
        assert_eq!(
            super::inventory(&endpoint).await,
            serde_json::json!({"errors":{"engine":"timeout"}})
        );
        assert_eq!(start.elapsed().as_secs(), 5);
    }

    // bollard handles unix:// only on Unix builds.
    #[cfg(unix)]
    #[test]
    fn absolute_paths_are_unix_sockets_even_with_a_scheme_like_part() {
        let scratch = Scratch::new();
        let root = scratch.0.to_str().expect("ASCII path");
        // Neither path exists: the directory is new and empty.
        for path in [format!("{root}/engine.sock"), format!("{root}/ctx://engine.sock")] {
            assert_eq!(refusal(&path), format!("Socket not found: {path}"));
        }
        assert_eq!(
            refusal(&format!("unix://{root}/engine.sock")),
            format!("Socket not found: {root}/engine.sock")
        );
    }

    // Under `platform` so the hosted Linux job's `platform::` filter runs it.
    mod platform {
        use super::super::reach;

        /// The failure of a first contact with `endpoint`, which must fail.
        async fn unreached(
            endpoint: &str,
            name_unreachable_endpoint: bool,
        ) -> crate::model::Failure {
            match reach(endpoint, name_unreachable_endpoint).await {
                Ok(_) => panic!("{endpoint} answered"),
                Err(failure) => failure,
            }
        }

        #[tokio::test]
        async fn docker_unreachable_names_the_endpoint() {
            #[cfg(unix)]
            let (_scratch, endpoint) = {
                let scratch = super::Scratch::new();
                // The directory is new and empty: no socket was ever opened there.
                let endpoint = format!("unix://{}/engine.sock", scratch.0.display());
                (scratch, endpoint)
            };
            #[cfg(windows)]
            let endpoint = format!("npipe:////./pipe/hamn-never-opened-{}", std::process::id());
            let failure = unreached(&endpoint, true).await;
            assert_eq!(failure.code, "dockerUnreachable", "{}", failure.message);
            assert!(failure.message.contains(&endpoint), "{}", failure.message);
        }

        /// `unix://` for a path in `scratch` that exists but is a regular
        /// file, so connecting to it fails (`ENOTSOCK` on macOS,
        /// `ECONNREFUSED` on Linux). A socket whose listener was closed is
        /// not used: a child that another test forks while the listener is
        /// open holds a copy of it until `exec`, and a connection made then
        /// succeeds and is cut off, which is not a failed connection.
        #[cfg(unix)]
        fn not_a_socket(scratch: &super::Scratch, name: &str) -> String {
            let path = scratch.0.join(name);
            std::fs::write(&path, b"").expect("create file");
            format!("unix://{}", path.display())
        }

        #[cfg(unix)]
        fn unreachable_message(endpoint: &str) -> String {
            format!("cannot reach the Docker Engine at {endpoint}: ")
        }

        // This one fails at the first request, after the client was built.
        #[cfg(unix)]
        #[tokio::test]
        async fn failed_connections_are_unreachable_and_name_the_endpoint() {
            let scratch = super::Scratch::new();
            let endpoint = not_a_socket(&scratch, "engine.sock");
            let failure = unreached(&endpoint, true).await;
            assert_eq!(failure.code, "dockerUnreachable", "{}", failure.message);
            assert!(
                failure.message.starts_with(&unreachable_message(&endpoint)),
                "{}",
                failure.message
            );
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn without_naming_an_unreached_engine_keeps_docker_unavailable() {
            let scratch = super::Scratch::new();
            let missing = scratch.0.join("engine.sock");
            let failure = unreached(&format!("unix://{}", missing.display()), false).await;
            assert_eq!(
                (failure.code.as_str(), failure.message),
                (
                    "dockerUnavailable",
                    format!("Socket not found: {}", missing.display())
                )
            );
            let failure = unreached(&not_a_socket(&scratch, "file.sock"), false).await;
            assert_eq!(failure.code, "dockerUnavailable", "{}", failure.message);
        }

        // A socket whose listener never accepts: the kernel completes the
        // connection, and the `/version` answer never comes. The paused
        // clock jumps to the 30-second deadline once nothing else can run.
        // A timeout cannot tell an absent Engine from a stalled one, so it
        // is never `dockerUnreachable`, on first contact included.
        #[cfg(unix)]
        #[tokio::test(start_paused = true)]
        async fn a_first_contact_that_times_out_stays_docker_unavailable() {
            let scratch = super::Scratch::new();
            let path = scratch.0.join("silent.sock");
            let _listener = std::os::unix::net::UnixListener::bind(&path).expect("bind socket");
            let endpoint = format!("unix://{}", path.display());
            for name_unreachable_endpoint in [true, false] {
                let failure = unreached(&endpoint, name_unreachable_endpoint).await;
                assert_eq!(
                    (failure.code.as_str(), failure.message.as_str()),
                    ("dockerUnavailable", "Timeout error"),
                    "naming: {name_unreachable_endpoint}"
                );
            }
        }

        /// A fake Engine on a new socket in `scratch`: it answers one
        /// connection with each of `bodies` as JSON, in order, then closes
        /// its listener and puts a regular file at the socket's path (as
        /// `not_a_socket`), so the next connection fails. It does both before
        /// it writes the last answer, so the client cannot connect in between.
        #[cfg(unix)]
        fn engine(scratch: &super::Scratch, bodies: &'static [&'static str]) -> String {
            use std::io::{BufRead, Write};
            let path = scratch.0.join("engine.sock");
            let mut listener = Some(std::os::unix::net::UnixListener::bind(&path).expect("bind"));
            let endpoint = format!("unix://{}", path.display());
            std::thread::spawn(move || {
                for (index, body) in bodies.iter().enumerate() {
                    let (stream, _) = listener
                        .as_ref()
                        .expect("listening")
                        .accept()
                        .expect("accept");
                    if index + 1 == bodies.len() {
                        listener = None;
                        let file = path.with_extension("file");
                        std::fs::write(&file, b"").expect("create file");
                        std::fs::rename(&file, &path).expect("replace socket");
                    }
                    let mut reader = std::io::BufReader::new(&stream);
                    let mut line = String::new();
                    while reader.read_line(&mut line).expect("read request") > 2 {
                        line.clear();
                    }
                    write!(
                        &stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .expect("answer");
                }
            });
            endpoint
        }

        #[cfg(unix)]
        const VERSION: &str = r#"{"ApiVersion":"1.47","Version":"27.0.0"}"#;
        #[cfg(unix)]
        const INSPECTED: &str = r#"{"Id":"0123","Name":"/web","State":{"Status":"running"}}"#;

        #[cfg(unix)]
        fn request(words: &[&str], name: Option<&str>) -> crate::model::Request {
            crate::model::Request {
                words: words.iter().map(|word| (*word).to_owned()).collect(),
                name: name.map(str::to_owned),
                ..Default::default()
            }
        }

        // The Engine answered `/version`, then could no longer be connected to.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_failed_connection_after_first_contact_is_unreachable() {
            let list = request(&["docker", "containers", "list"], None);
            let scratch = super::Scratch::new();
            let endpoint = engine(&scratch, &[VERSION]);
            let failure = super::super::run(&list, &endpoint, None, true)
                .await
                .expect_err("connection failed");
            assert_eq!(failure.code, "dockerUnreachable", "{}", failure.message);
            assert!(
                failure.message.starts_with(&unreachable_message(&endpoint)),
                "{}",
                failure.message
            );
            let scratch = super::Scratch::new();
            let endpoint = engine(&scratch, &[VERSION]);
            let failure = super::super::run(&list, &endpoint, None, false)
                .await
                .expect_err("connection failed");
            assert_eq!(failure.code, "dockerUnavailable", "{}", failure.message);
        }

        // A connection that failed sent nothing, so the mutation did not
        // happen. Without naming, the code stays the earlier `outcomeUnknown`.
        #[cfg(unix)]
        #[tokio::test]
        async fn a_mutation_whose_connection_failed_was_not_sent_and_is_unreachable() {
            let stop = request(&["docker", "containers", "stop"], Some("web"));
            let scratch = super::Scratch::new();
            let endpoint = engine(&scratch, &[VERSION, INSPECTED]);
            let failure = super::super::run(&stop, &endpoint, None, true)
                .await
                .expect_err("connection failed");
            assert_eq!(failure.code, "dockerUnreachable", "{}", failure.message);
            assert!(
                failure.message.starts_with(&unreachable_message(&endpoint)),
                "{}",
                failure.message
            );
            let scratch = super::Scratch::new();
            let endpoint = engine(&scratch, &[VERSION, INSPECTED]);
            let failure = super::super::run(&stop, &endpoint, None, false)
                .await
                .expect_err("connection failed");
            assert_eq!(failure.code, "outcomeUnknown", "{}", failure.message);
        }

        #[cfg(unix)]
        #[tokio::test]
        async fn only_macos_keeps_docker_unavailable_for_an_unreached_engine() {
            let scratch = super::Scratch::new();
            let endpoint = format!("unix://{}/engine.sock", scratch.0.display());
            let failure = unreached(&endpoint, super::super::NAME_UNREACHABLE_ENDPOINT).await;
            let expected = if cfg!(target_os = "macos") {
                "dockerUnavailable"
            } else {
                "dockerUnreachable"
            };
            assert_eq!(failure.code, expected, "{}", failure.message);
        }

        // A timeout after the request was sent keeps the code it had before
        // `classify`: a read is `dockerUnavailable`, and a mutation that may
        // already have been applied is `outcomeUnknown`.
        #[test]
        fn a_timeout_is_never_unreachable() {
            use super::super::{classify, failure, mutation_failure};
            let endpoint = "tcp://192.0.2.1:2375";
            for name_unreachable_endpoint in [true, false] {
                for (otherwise, code) in [
                    (failure as fn(_) -> _, "dockerUnavailable"),
                    (mutation_failure, "outcomeUnknown"),
                ] {
                    let failure = classify(
                        endpoint,
                        name_unreachable_endpoint,
                        bollard::errors::Error::RequestTimeoutError,
                        otherwise,
                    );
                    assert_eq!(
                        (failure.code.as_str(), failure.message.as_str()),
                        (code, "Timeout error"),
                        "naming: {name_unreachable_endpoint}"
                    );
                }
            }
        }

        /// An error whose source is `cause`, as the HTTP client wraps the
        /// operating system's error of a failed connect.
        #[derive(Debug)]
        struct Wrapped(std::io::Error);

        impl std::fmt::Display for Wrapped {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("client error (Connect)")
            }
        }

        impl std::error::Error for Wrapped {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        // A TCP connect the kernel gave up on is a timeout, at any depth of
        // the chain; a refused or other failed connect is not.
        #[test]
        fn a_connect_that_timed_out_is_a_timeout() {
            use super::super::timed_out;
            use std::io::{Error, ErrorKind};
            let timed_out_connect = || Error::from(ErrorKind::TimedOut);
            assert!(timed_out(&timed_out_connect()));
            assert!(timed_out(&Wrapped(timed_out_connect())));
            assert!(timed_out(&Wrapped(Error::other(Wrapped(
                timed_out_connect()
            )))));
            for kind in [
                ErrorKind::ConnectionRefused,
                ErrorKind::NotFound,
                ErrorKind::Other,
            ] {
                assert!(!timed_out(&Wrapped(Error::from(kind))), "{kind:?}");
            }
            assert!(!timed_out(&bollard::errors::Error::RequestTimeoutError));
        }

        #[tokio::test]
        async fn an_endpoint_that_cannot_be_parsed_is_not_unreachable() {
            let failure = unreached("relative/engine.sock", true).await;
            assert_eq!(
                (failure.code.as_str(), failure.message.as_str()),
                (
                    "dockerUnavailable",
                    "URI scheme is not supported: relative/engine.sock"
                )
            );
        }
    }

    #[test]
    fn uris_keep_their_scheme_and_the_thirty_second_deadline() {
        let docker = connect("tcp://127.0.0.1:9").expect("building a tcp client opens no connection");
        assert_eq!(docker.timeout(), std::time::Duration::from_secs(30));
        assert_eq!(
            refusal("relative/engine.sock"),
            "URI scheme is not supported: relative/engine.sock"
        );
    }
}
