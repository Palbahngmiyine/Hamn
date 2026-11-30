use crate::model::{Failure, Request, Result};
use bollard::{Docker, query_parameters::*};
use futures_util::TryStreamExt;
use serde_json::{Value, json};

/// The code for a failed read, or for a failure before a mutation was sent.
/// `engineError` is a 5xx answer: the daemon was reached and failed, for
/// example on a storage error. `dockerUnavailable` is everything that is not
/// a classified Engine answer, in particular a daemon that cannot be reached.
fn failure(error: bollard::errors::Error) -> Failure {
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

fn mutation_failure(error: bollard::errors::Error) -> Failure {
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

fn confirmation_failure(error: bollard::errors::Error) -> Failure {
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
fn connect(endpoint: &str) -> Result<Docker> {
    let host = if endpoint.starts_with('/') {
        format!("unix://{endpoint}")
    } else {
        endpoint.to_owned()
    };
    Ok(Docker::connect_with_host(&host)
        .map_err(failure)?
        .with_timeout(std::time::Duration::from_secs(30)))
}

pub async fn execute(
    request: &Request,
    endpoint: &str,
    events: Option<&crate::stream::Events>,
) -> Result<Value> {
    let docker = connect(endpoint)?
        .negotiate_version()
        .await
        .map_err(failure)?;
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
    use super::connect;

    fn refusal(endpoint: &str) -> String {
        match connect(endpoint) {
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
