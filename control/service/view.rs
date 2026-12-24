//! What `vm status` and `vm list` say, in the members of macOS. Reads records,
//! the opener and, only when something is on, the engine. Changes nothing but
//! what requirement 5.6 has `vm list` remove. Safe to drop at every await.
use super::{
    address::{Openers, Run, Seen},
    engine::Engines,
    policy::Listen,
    store::{Outcome, Record, Service, Store},
    switch::{self, Started},
    wake::Context,
};
use crate::model::{Failure, Result};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// Within 3 s; what did not answer is `unknown` with a reason. Also of a
/// service whose records are damaged or of another home (`Service::recorded`).
/// `started`: adds `startedTargets` and `warnings` of a `vm start`.
pub async fn status(context: &Context, openers: &Openers, started: Option<&Started>) -> Result<Value> {
    let service = context.service();
    let mut row = row(service, &context.store, openers).await?.ok_or_else(|| switch::missing(&context.name))?;
    let operation = service.operation();
    row["lastOperation"] = match operation.time_ms {
        0 => Value::Null,
        time => json!({
            "operation": operation.operation,
            "phase": operation.phase,
            "status": operation.status,
            "timeMs": time,
        }),
    };
    if let Some(started) = started {
        let targets = started.targets.iter();
        let targets = targets.map(|(name, result, message)| json!({"name": name, "result": result, "message": message}));
        row["startedTargets"] = targets.collect();
        row["warnings"] = json!(started.warnings);
    }
    Ok(row)
}
/// One look at the engines for all rows. No service: an empty array, and no
/// file or directory is made.
pub async fn list(store: &Arc<Store>, _engines: &Engines, openers: &Openers) -> Result<Value> {
    // What it cannot remove now it finds again the next time.
    if let Err(failure) = openers.sweep(store).await {
        eprintln!("hamn: {}", failure.message);
    }
    let names = store.services()?;
    let rows = names.iter().map(async |name| row(store.service(name)?, store, openers).await);
    let rows: Vec<Option<Value>> = futures_util::future::try_join_all(rows).await?;
    Ok(rows.into_iter().flatten().collect())
}

/// `None`: it is not registered.
async fn row(service: Service<'_>, store: &Arc<Store>, openers: &Openers) -> Result<Option<Value>> {
    if !service.is_registered()? {
        return Ok(None);
    }
    let mut row = json!({
        "kind": "Service",
        "name": service.name,
        "state": "unknown",
        "directory": service.dir(),
    });
    let settings = service.definition().and_then(|definition| Ok((definition, service.spec()?)));
    let (definition, spec) = match settings {
        Ok((Some(definition), Some(spec))) => (definition, spec),
        // Deleted since.
        Ok(_) => return Ok(None),
        Err(failure) => {
            row["configurationError"] = failure.message.into();
            return Ok(Some(row));
        }
    };
    let shown = definition.json().map_err(|_| Failure::new("operationFailed", "out of memory"))?;
    let mut shown: Value = serde_json::from_slice(shown.as_bytes())
        .map_err(|error| Failure::new("operationFailed", format!("the settings are no JSON: {error}")))?;
    // The values are for the build only.
    if let Some(build) = shown["image"]["build"].as_object_mut() {
        build.retain(|member, _| matches!(member.as_str(), "context" | "dockerfile"));
    }
    for member in ["protocol", "port", "image", "cpus", "memoryMiB", "rootGiB", "idleSeconds", "data", "connects"] {
        row[member] = shown[member].take();
    }
    row["image"]["id"] = spec.image_id.as_str().into();
    row["address"] = spec.listen.map(address).into();
    row["atLogin"] = spec.at_login.into();
    if row["connects"].is_null() {
        row["connects"] = json!([]);
    }
    row["definitionVersion"] = spec.version.as_str().into();
    if let Err(failure) = service.holdings() {
        row["recordError"] = failure.message.into();
    }
    row["lastResult"] = last_result(service);

    let look = async {
        // After a damaged record two can be asked, and one has it.
        for opener in openers.of(service, store) {
            match opener.seen(service, &spec).await? {
                Seen::Closed => {}
                seen => return Ok(seen),
            }
        }
        Result::Ok(Seen::Closed)
    };
    let seen = tokio::time::timeout(Duration::from_secs(3), look).await;
    let (state, reason) = match seen {
        Ok(Ok(Seen::Closed)) => ("stopped".into(), None),
        Ok(Ok(Seen::Lost(reason))) => ("closed".into(), Some(format!("{reason}; vm start opens it again"))),
        Ok(Ok(Seen::Open(Run::Asleep))) => ("asleep".into(), None),
        Ok(Ok(Seen::Open(Run::Changing | Run::Silent))) => {
            ("unknown".into(), Some("a run begins or ends and does not answer yet".into()))
        }
        Ok(Ok(Seen::Open(Run::On(report)))) => {
            row["readySinceMs"] = report.ready_since_ms.into();
            if let Some(counts) = report.counts {
                row["openConnections"] = counts.open.into();
                row["lastActivityMs"] = counts.last_activity_ms.into();
            }
            (report.state, None)
        }
        Ok(Err(failure)) => ("unknown".into(), Some(failure.message)),
        Err(_) => ("unknown".into(), Some("no answer within 3 s".into())),
    };
    (row["state"], row["reason"]) = (state.into(), reason.into());
    Ok(Some(row))
}
fn address(listen: Listen) -> String {
    format!("{}:{}", if listen.ipv6 { "[::1]" } else { "127.0.0.1" }, listen.port)
}
/// The members of macOS; `null` when it was never tried.
fn last_result(service: Service<'_>) -> Value {
    match service.read::<Outcome>(Record::Outcome) {
        Ok(None) => Value::Null,
        Ok(Some(outcome)) => json!({
            "result": outcome.result,
            "reason": outcome.reason.as_deref().unwrap_or("none"),
            "timeMs": outcome.time_ms,
            "message": outcome.message,
            "exitCode": outcome.exit_code,
            "signal": outcome.signal,
            "outOfMemory": outcome.out_of_memory.unwrap_or(false),
            "listeningPorts": outcome.listening_ports.unwrap_or_default(),
            "refusal": outcome.refusal,
            "failures": outcome.failures,
            "lastFailureMs": outcome.last_failure_ms,
        }),
        Err(failure) => json!({"error": failure.message}),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::{
        super::{
            address::Opener,
            store::{Kind, TestHome},
            systemd::tests::Fake,
        },
        *,
    };

    fn of(fake: &Fake) -> (Context, Openers) {
        let store = fake.home.store.clone();
        let mesh = super::super::mesh::Mesh::Sockets(store.clone());
        let openers = Openers { instead: Some(Opener::Systemd(fake.manager.clone())) };
        (Context { store, engines: Engines::default(), mesh, name: "web".into(), making: Default::default() }, openers)
    }

    /// Requirements 13.22 and 14.4: asleep only when a connection wakes it.
    #[tokio::test]
    async fn the_state_is_that_of_the_address_and_of_the_run() {
        let fake = Fake::new("states", TestHome::CONFIG);
        let (context, openers) = of(&fake);
        let state = async || {
            let row = status(&context, &openers, None).await.unwrap();
            (row["state"].as_str().unwrap().to_owned(), row["reason"].as_str().unwrap_or_default().to_owned())
        };
        // Never started: nobody is asked.
        fake.open().await.unwrap();
        assert_eq!(state().await, ("stopped".into(), String::new()));
        fake.web().update_holdings(|holdings| holdings.opener = Some(Kind::Systemd)).unwrap();
        assert_eq!(state().await, ("asleep".into(), String::new()));
        fake.set(|state| state.run = "deactivating");
        let (word, reason) = state().await;
        assert!(word == "unknown" && reason.contains("begins or ends"), "{word} {reason}");
        fake.set(|state| (state.run, state.socket) = ("inactive", "failed"));
        let (word, reason) = state().await;
        assert!(word == "closed" && reason.ends_with("vm start opens it again"), "{word} {reason}");
        fake.manager.close(fake.web()).await.unwrap();
        assert_eq!(state().await, ("stopped".into(), String::new()));
    }

    #[tokio::test]
    async fn a_status_has_the_settings_and_the_last_result_but_no_secret() {
        let config = TestHome::CONFIG
            .replace("reference: nginx", "build: {context: /srv, dockerfile: /srv/D, args: {MODE: hunter2}}")
            .replace("  rootDisk", "  secrets: {KEY: hunter3}\n  rootDisk")
            .replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]\nenv: {LEVEL: hunter4}\natLogin: true");
        let fake = Fake::new("row", &config);
        let (context, openers) = of(&fake);
        let web = fake.web();
        let row = status(&context, &openers, None).await.unwrap();
        for (member, value) in [
            ("kind", json!("Service")),
            ("name", json!("web")),
            ("directory", json!(web.dir())),
            ("address", json!("127.0.0.1:18080")),
            ("protocol", json!("http")),
            ("port", json!(80)),
            ("cpus", json!(1)),
            ("memoryMiB", json!(128)),
            ("rootGiB", json!(1)),
            ("idleSeconds", json!(60)),
            ("atLogin", json!(true)),
            ("data", Value::Null),
            ("connects", json!([])),
            ("definitionVersion", json!(web.version().unwrap())),
            ("lastResult", Value::Null),
            ("lastOperation", Value::Null),
        ] {
            assert_eq!(row.get(member), Some(&value), "{member}");
        }
        assert_eq!(row["image"]["build"], json!({"context": "/srv", "dockerfile": "/srv/D"}));
        assert_eq!(row["image"]["id"].as_str().map(str::len), Some(71));
        assert!(!row.to_string().contains("hunter"), "{row}");

        let failed = Outcome {
            schema_version: 1,
            result: "failed".into(),
            reason: Some("exited".into()),
            time_ms: 5,
            message: Some("it ended".into()),
            exit_code: Some(3),
            token: Some("secret token".into()),
            ..Outcome::default()
        };
        web.write(Record::Outcome, &failed).unwrap();
        web.update_operation(|now| (now.operation, now.status) = ("vm stop".into(), "completed".into())).unwrap();
        let started = Started {
            launched: true,
            address: None,
            targets: vec![("db".into(), "failed", Some("why".into()))],
            warnings: vec!["w".into()],
        };
        let row = status(&context, &openers, Some(&started)).await.unwrap();
        let last = json!({
            "result": "failed", "reason": "exited", "timeMs": 5, "message": "it ended", "exitCode": 3, "signal": null,
            "outOfMemory": false, "listeningPorts": [], "refusal": null, "failures": 0, "lastFailureMs": null,
        });
        assert_eq!(row["lastResult"], last);
        assert_eq!(row["lastOperation"]["operation"], "vm stop");
        assert_eq!(row["startedTargets"], json!([{"name": "db", "result": "failed", "message": "why"}]));
        assert_eq!(row["warnings"], json!(["w"]));
    }

    /// `vm stop` answers with the status, so damage is told in it.
    #[tokio::test]
    async fn what_cannot_be_read_is_told_and_is_no_failure() {
        let fake = Fake::new("damaged", TestHome::CONFIG);
        let (context, openers) = of(&fake);
        let damage = |file: &str| crate::private_files::replace(&fake.web().dir().join(file), b"{").unwrap();
        damage("service-result.json");
        damage("operation.json");
        let row = status(&context, &openers, None).await.unwrap();
        assert!(row["lastResult"]["error"].is_string() && row["recordError"].is_null() && row["state"] == "stopped");
        damage("service-engine.json");
        let row = status(&context, &openers, None).await.unwrap();
        assert!(row["recordError"].as_str().is_some_and(|text| text.contains("service-engine.json")), "{row}");
        assert_eq!(row["state"], "stopped");
        damage("config.yaml");
        let row = status(&context, &openers, None).await.unwrap();
        assert!(row["configurationError"].is_string() && row["state"] == "unknown", "{row}");
        fake.web().set_deleted(true).unwrap();
        assert_eq!(status(&context, &openers, None).await.unwrap_err().code, "notFound");
    }

    #[tokio::test]
    async fn the_list_has_all_that_are_registered_and_closes_what_is_not() {
        let fake = Fake::new("rows", TestHome::CONFIG);
        let (context, openers) = of(&fake);
        fake.open().await.unwrap();
        fake.home.add("broken", "x");
        fake.home.add("gone", TestHome::CONFIG);
        fake.home.store.service("gone").unwrap().set_deleted(true).unwrap();
        let rows = list(&context.store, &context.engines, &openers).await.unwrap();
        let names: Vec<&str> = rows.as_array().unwrap().iter().map(|row| row["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["broken", "web"]);
        assert!(rows[0]["configurationError"].is_string() && rows[1]["configurationError"].is_null());
        assert_eq!(fake.files().len(), 3);

        std::fs::remove_dir_all(fake.web().dir()).unwrap();
        let rows = list(&context.store, &context.engines, &openers).await.unwrap();
        assert_eq!(rows.as_array().map(Vec::len), Some(1));
        assert!(fake.files().is_empty() && !fake.is_open());
    }
}
