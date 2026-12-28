//! What the `vm` commands of Windows have to tell apart: a name is that of a
//! service or of a WSL distribution. A registered service has it (requirement
//! 15.4), and a distribution of the same name is left to `wsl.exe`.
use super::{
    address::Openers,
    clock,
    policy::system::System,
    resident,
    store::{On, Place, Record, Service, Store},
    wsl::{self, Windows},
};
use crate::{
    model::{Failure, Request, Result},
    platform::wsl_parse::Distro,
    query_process,
};
use serde_json::Value;
use std::{sync::Arc, time::Duration};

/// Whether this command is for a service. In another case it is one too: no
/// distribution has this name in `vm` commands, and `Store::service` tells how
/// the service is spelled. Without a registered service `vm delete` has work
/// where a deleted one has left its folder.
pub fn is_service(store: &Store, operation: &str, name: &str) -> Result<bool> {
    // WSL allows a dot in a name, for one.
    if store.home.service(name).is_none() {
        return Ok(false);
    }
    for found in store.services()?.iter().filter(|found| found.eq_ignore_ascii_case(name)) {
        if store.service(found)?.is_registered()? {
            return Ok(true);
        }
    }
    Ok(operation == "vm delete" && store.service(name).is_ok_and(|service| service.dir().is_dir()))
}
/// For what only a service has, with a name that none has.
pub fn no_service(operation: &str, name: &str) -> Failure {
    Failure::new("notFound", format!("{operation} is for a service, and none is named {name}; vm list shows them"))
}

/// Before a distribution is started or stopped: not for a command that was
/// confirmed for a service (`Request::service`), which can be gone since. The stop
/// of a distribution ends all that runs in it.
pub fn is_meant(request: &Request, name: &str) -> Result<()> {
    if request.service { Err(no_service(&request.operation(), name)) } else { Ok(()) }
}

/// `vm list`: the services and then the distributions. Without a service, what
/// it was before there were any, also its failures; with one, WSL need not be
/// there.
pub fn rows(services: Vec<Value>, distributions: Result<Vec<Distro>>) -> Result<Value> {
    let distributions = match distributions {
        Err(failure) if services.is_empty() => return Err(failure),
        Err(failure) => {
            query_process::report(format!("cannot list the WSL distributions: {}", failure.message));
            Vec::new()
        }
        Ok(distributions) => distributions,
    };
    let is_hidden = |found: &Distro| {
        services.iter().any(|row| row["name"].as_str().is_some_and(|name| name.eq_ignore_ascii_case(&found.name)))
    };
    let shown = distributions.iter().map(|found| {
        let mut row = found.row();
        if is_hidden(found) {
            // An action on this row would be one on the service.
            row["targetable"] = false.into();
            row["reason"] = wsl::beside(found).into();
        }
        row
    });
    let shown: Vec<_> = shown.collect();
    Ok(services.iter().cloned().chain(shown).collect())
}

/// Before `vm apply` begins (requirement 15.4).
pub async fn admits(windows: &Windows, store: &Store, name: &str) -> Result<()> {
    // One that is there keeps its name, whatever was installed since.
    if store.system != System::Windows || store.service(name)?.is_registered()? {
        return Ok(());
    }
    let is_named = match windows.distributions().await {
        // Without WSL there are none.
        Err(failure) if failure.code == "platformUnavailable" => windows.has(name).await,
        Err(failure) => Err(failure),
        Ok(distributions) => return wsl::name_is_free(name, &distributions),
    };
    let is_named = is_named.map_err(|failure| Failure {
        message: format!("cannot tell whether a WSL distribution is named {name}: {}", failure.message),
        ..failure
    })?;
    if is_named { Err(wsl::is_taken(name)) } else { Ok(()) }
}

/// How long a run has to end before its distribution does.
const ENDS: Duration = Duration::from_secs(20);

/// Before `vm stop` turns a distribution off (requirement 15.9): the services
/// that run there are stopped, and none of them turns it on again before a
/// connection or a `vm start`. Gives the names of those that were on; `is_on`:
/// the distribution is, so that something can run there which no process holds
/// any more. After a failure the distribution must stay on: a service without
/// idleSeconds would start it again.
pub async fn rest(store: &Arc<Store>, openers: &Openers, distribution: &str, is_on: bool) -> Result<Vec<String>> {
    let not_stopped = |code: &str, why: String| {
        Failure::new(code, format!("the distribution {distribution} was not stopped: {why}"))
    };
    let open = resident::listed(store)?.open;
    let boot = clock::boot().ok();
    let (mut names, mut left) = (Vec::new(), Vec::new());
    for name in store.services()? {
        let service = Service { store, name: &name };
        match service.place() {
            Ok(Some(Place::Wsl { distribution: of, .. })) if of.eq_ignore_ascii_case(distribution) => {}
            Err(failure) if open.contains_key(&name) => {
                let why = format!("whether service {name} runs in it cannot be told: {}", failure.message);
                return Err(not_stopped(&failure.code, why));
            }
            _ => continue,
        }
        // Until its container has ended, also when the process was killed.
        let on = service.read::<On>(Record::On);
        let is_promised = on.is_ok_and(|on| {
            on.is_some_and(|on| boot.as_ref().is_some_and(|boot| clock::same_boot(&on.host_boot, boot)))
        });
        if is_on && is_promised {
            left.push(name.clone());
        }
        names.push(name);
    }
    let rested = openers.rest(store, names.clone(), ENDS).await;
    let rested = rested.map_err(|failure| not_stopped(&failure.code, failure.message))?;
    names.retain(|name| rested.contains(name) || left.contains(name));
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        platform::wsl_parse::parse_list_verbose,
        service::{
            commands,
            address::{Door, Opener, answers},
            fake_engine::App,
            resident::{change_list, listed},
            store::{LockName, TestHome},
            view,
            wake::bench::{Bench, client, until},
        },
    };
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    fn installed(names: &[&str]) -> Vec<Distro> {
        let rows: String = names.iter().map(|name| format!("  {name}    Running    2\n")).collect();
        parse_list_verbose(&format!("  NAME    STATE    VERSION\n{rows}")).unwrap()
    }

    #[test]
    fn what_was_confirmed_for_a_service_reaches_no_distribution() {
        for (action, service) in [("start", false), ("start", true), ("stop", false), ("stop", true)] {
            let request = Request { words: vec!["vm".into(), action.into()], service, ..Request::default() };
            let told = is_meant(&request, "Debian").map_err(|failure| (failure.code, failure.message));
            let refused = format!("vm {action} is for a service, and none is named Debian; vm list shows them");
            assert_eq!(told, if service { Err(("notFound".into(), refused)) } else { Ok(()) });
        }
    }

    #[test]
    fn a_registered_service_has_its_name_and_a_distribution_any_other() {
        let home = TestHome::of_windows("d-whose");
        let store = &home.store;
        assert!(!is_service(store, "vm stop", "web").unwrap());
        home.add("web", TestHome::CONFIG);
        home.add("gone", TestHome::CONFIG);
        store.service("gone").unwrap().set_deleted(true).unwrap();
        for (operation, name, expected) in [
            ("vm stop", "web", true),
            ("vm stop", "WEB", true),
            ("vm stop", "Ubuntu", false),
            ("vm start", "Ubuntu-24.04", false),
            ("vm delete", "web.", false),
            // Deleted, but not all of it, or its data is kept.
            ("vm stop", "gone", false),
            ("vm start", "Gone", false),
            ("vm delete", "gone", true),
            ("vm delete", "Ubuntu", false),
        ] {
            assert_eq!(is_service(store, operation, name).unwrap(), expected, "{operation} {name}");
        }
    }

    #[test]
    fn a_list_has_both_kinds_and_is_the_old_one_without_a_service() {
        let failure = || Failure::new("platformUnavailable", "no WSL");
        let plain: Value = installed(&["Ubuntu", "web"]).iter().map(Distro::row).collect();
        assert_eq!(rows(Vec::new(), Ok(installed(&["Ubuntu", "web"]))).unwrap(), plain);
        assert_eq!(rows(Vec::new(), Ok(Vec::new())).unwrap(), json!([]));
        assert_eq!(rows(Vec::new(), Err(failure())).unwrap_err().code, "platformUnavailable");

        let service = json!({"kind": "Service", "name": "web", "state": "asleep"});
        assert_eq!(rows(vec![service.clone()], Err(failure())).unwrap(), json!([service]));
        let both = rows(vec![service.clone()], Ok(installed(&["Ubuntu", "WEB"]))).unwrap();
        assert_eq!((&both[0], &both[1]), (&service, &plain[0]));
        assert_eq!((&both[2]["name"], &both[2]["platform"]), (&json!("WEB"), &json!("windows-wsl")));
        assert_eq!(both[2]["targetable"], false, "its actions would be those of the service");
        assert!(both[2]["reason"].as_str().unwrap().contains("wsl --terminate WEB"), "{both}");
    }

    #[tokio::test]
    async fn a_new_service_cannot_have_the_name_of_a_distribution() {
        let home = TestHome::of_windows("d-name");
        let (wsl, windows) = wsl::tests::Installed::new(&[("Ubuntu", 2)]);
        let told = async |name: &str| admits(&windows, &home.store, name).await.map_err(|failure| failure.code);
        assert_eq!(told("ubuntu").await, Err("conflict".into()));
        assert_eq!(told("web").await, Ok(()));
        // Registered before the distribution was installed.
        home.add("ubuntu", TestHome::CONFIG);
        assert_eq!(told("ubuntu").await, Ok(()));
        // The list breaks off, and what comes after that is not known.
        wsl.install("Debian\n");
        assert_eq!(told("debian").await, Err("coreProtocol".into()));
        // No WSL on this computer.
        wsl.fails(true);
        assert_eq!(told("web").await, Ok(()));
        // WSL has the names, and does not say more of them.
        let names = |arguments: &[&str]| match arguments {
            ["--list", "--all", "--quiet"] => Ok("Ubuntu\r\nDebian\r\n".into()),
            _ => Err("Error code: Wsl/0x80070422\r\n".into()),
        };
        let some = Windows { instead: Some(Arc::new(wsl::Fake { available_bytes: Default::default(), wsl: Box::new(names) })) };
        assert_eq!(admits(&some, &home.store, "debian").await.unwrap_err().code, "conflict");
        admits(&some, &home.store, "web").await.unwrap();
        // Elsewhere nobody is asked.
        let mut linux = TestHome::new("d-linux");
        std::sync::Arc::get_mut(&mut linux.store).expect("just made").system = System::Linux;
        let asked = wsl.asked.lock().unwrap().len();
        admits(&windows, &linux.store, "ubuntu").await.unwrap();
        assert_eq!(wsl.asked.lock().unwrap().len(), asked);
    }

    /// Requirement 15.9: one without idleSeconds is on again after every end, but
    /// not after this one.
    #[tokio::test]
    async fn a_distribution_that_is_stopped_is_not_started_by_its_services() {
        let (mut bench, wsl) = Bench::in_wsl("d-rest").await;
        let always = bench.add("always", &bench.app, "").await;
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        let sleeps = bench.add("sleeps", &bench.app, "idleSeconds: 60").await;
        bench.place = None;
        bench.add("elsewhere", &bench.app, "").await;
        for name in ["always", "web", "sleeps", "elsewhere"] {
            change_list(&bench.store, |open| { open.insert(name.into(), Default::default()); }).await.unwrap();
            bench.host.command(crate::service::resident::Command::Sync { service: name.into() }).await.unwrap();
        }
        let _client = client(web).await.unwrap();
        until("on", async || {
            let on = async |name| bench.report(name).await.is_some_and(|report| report.state == "running");
            on("always").await && on("web").await && on("elsewhere").await
        })
        .await;
        let mut on = rest(&bench.store, &bench.openers, "ubuntu", true).await.unwrap();
        on.sort();
        assert_eq!(on, ["always", "web"]);
        for name in ["always", "web", "sleeps"] {
            assert!(!bench.container(name).0 && !bench.promised(name), "{name} has ended before its distribution");
            assert!(listed(&bench.store).unwrap().open[name].do_not_wake, "{name}");
        }
        assert!(bench.container("elsewhere").0 && !listed(&bench.store).unwrap().open["elsewhere"].do_not_wake);
        wsl.turn("Ubuntu", false);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(!wsl.asked.lock().unwrap().iter().any(|asked| asked.contains("--exec")), "it was turned on");
        assert_eq!(bench.container("always").1.len(), 1);

        // Requirements 13.14 and 15.9: a connection is one that wakes it.
        wsl.turn("Ubuntu", true);
        client(always).await.unwrap();
        client(sleeps).await.unwrap();
        assert!(!listed(&bench.store).unwrap().open["always"].do_not_wake);
    }

    /// Its definition was damaged while it runs, and it would start the
    /// distribution again.
    #[tokio::test]
    async fn a_service_without_a_readable_definition_is_stopped_as_well() {
        let (bench, wsl) = Bench::in_wsl("d-broken").await;
        for name in ["broken", "other"] {
            bench.add(name, &bench.app, "").await;
            change_list(&bench.store, |open| { open.insert(name.into(), Default::default()); }).await.unwrap();
            bench.host.command(crate::service::resident::Command::Sync { service: name.into() }).await.unwrap();
        }
        let state = async |name| bench.report(name).await.unwrap().state;
        until("on", async || state("broken").await == "running" && state("other").await == "running").await;
        bench.home.add("broken", "no definition");
        assert_eq!(bench.openers.rest(&bench.store, vec!["broken".into()], ENDS).await.unwrap(), ["broken"]);
        wsl.turn("Ubuntu", false);
        bench.engine.off(true);
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(state("broken").await, "");
        assert!(listed(&bench.store).unwrap().open["broken"].do_not_wake);
        // What it would do as well.
        until("another try", async || state("other").await == "starting").await;
    }

    /// It was told to rest, and `vm apply` gives it another address meanwhile.
    #[tokio::test]
    async fn a_new_address_is_opened_while_the_service_rests() {
        let (bench, _wsl) = Bench::in_wsl("d-moved").await;
        let sync = async || {
            bench.host.command(crate::service::resident::Command::Sync { service: "web".into() }).await.unwrap();
        };
        let old = bench.add("web", &bench.app, "").await;
        change_list(&bench.store, |open| { open.insert("web".into(), Default::default()); }).await.unwrap();
        sync().await;
        until("on", async || bench.report("web").await.unwrap().state == "running").await;
        assert_eq!(bench.openers.rest(&bench.store, vec!["web".into()], ENDS).await.unwrap(), ["web"]);
        let new = bench.register("web", &bench.app, "").await;
        assert_ne!(old, new);
        sync().await;
        assert!(tokio::net::TcpStream::connect(old).await.is_err());
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(bench.is_asleep("web").await, "nobody asked for it yet");
        client(new).await.unwrap();
    }

    /// The record comes before the end of the distribution, or there is none.
    #[tokio::test]
    async fn a_distribution_stays_on_when_its_services_cannot_be_told() {
        let (bench, _wsl) = Bench::in_wsl("d-record").await;
        bench.add("web", &bench.app, "").await;
        change_list(&bench.store, |open| { open.insert("web".into(), Default::default()); }).await.unwrap();
        let _held = bench.store.try_lock(LockName::OpenList).unwrap().unwrap();
        assert_eq!(rest(&bench.store, &bench.openers, "Ubuntu", true).await.unwrap_err().code, "conflict");
    }

    /// What is written does not reach a run that tries again by itself.
    #[tokio::test]
    async fn a_distribution_stays_on_when_the_process_of_its_services_does_not_answer() {
        let (bench, wsl) = Bench::in_wsl("d-unheard").await;
        bench.add("web", &bench.app, "").await;
        change_list(&bench.store, |open| { open.insert("web".into(), Default::default()); }).await.unwrap();
        let client = Opener::Resident(resident::Client::new(bench.store.clone()));
        let openers = Openers { instead: Some(client) };
        // None is there, and none is started for this.
        assert_eq!(rest(&bench.store, &openers, "Ubuntu", true).await.unwrap(), Vec::<String>::new());

        let _runs = bench.store.try_lock(LockName::Host).unwrap().unwrap();
        let unreached = rest(&bench.store, &openers, "Ubuntu", true).await.unwrap_err();
        assert!(unreached.message.starts_with("the distribution Ubuntu was not stopped: "), "{}", unreached.message);
        let door = Door::open(&resident::channel(&bench.store)).unwrap();
        let hangs = tokio::spawn(answers(door, 64, CancellationToken::new(), |_| std::future::pending()));
        let silent = openers.rest(&bench.store, vec!["web".into()], Duration::from_secs(1)).await;
        assert!(silent.unwrap_err().message.contains("did not answer"));
        hangs.abort();
        assert!(wsl.asked.lock().unwrap().iter().all(|asked| asked.starts_with("--list")));
    }

    fn damage(bench: &Bench, name: &str, record: &str) {
        std::fs::write(bench.store.service(name).unwrap().dir().join(record), b"{").unwrap();
    }
    async fn opened(bench: &Bench, name: &str, lines: &str) {
        bench.add(name, &bench.app, lines).await;
        change_list(&bench.store, |open| { open.insert(name.into(), Default::default()); }).await.unwrap();
        bench.host.command(resident::Command::Sync { service: name.into() }).await.unwrap();
    }

    /// Its run knows its engine, and would start the distribution for a stop.
    #[tokio::test]
    async fn a_service_whose_engine_record_is_damaged_is_stopped_as_well() {
        let (bench, wsl) = Bench::in_wsl("d-damaged").await;
        opened(&bench, "web", "").await;
        until("on", async || bench.report("web").await.unwrap().state == "running").await;
        damage(&bench, "web", "service-engine.json");
        assert_eq!(rest(&bench.store, &bench.openers, "Ubuntu", true).await.unwrap(), ["web"]);
        assert!(listed(&bench.store).unwrap().open["web"].do_not_wake);
        wsl.turn("Ubuntu", false);
        bench.engine.off(true);
        bench.engine.on();
        let before = bench.engine.requests().len();
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert_eq!(bench.engine.requests()[before..], [String::new(); 0]);
    }

    #[tokio::test]
    async fn a_distribution_stays_on_for_an_open_service_of_which_nothing_tells_where_it_runs() {
        let (bench, _wsl) = Bench::in_wsl("d-nowhere").await;
        opened(&bench, "web", "idleSeconds: 60").await;
        damage(&bench, "web", "service-engine.json");
        let failure = rest(&bench.store, &bench.openers, "Ubuntu", true).await.unwrap_err();
        let expected = "the distribution Ubuntu was not stopped: whether service web runs in it cannot be told: ";
        assert!(failure.message.starts_with(expected), "{}", failure.message);
        // Closed: nothing begins by itself, and nothing goes on.
        change_list(&bench.store, |open| { open.remove("web"); }).await.unwrap();
        assert!(rest(&bench.store, &bench.openers, "Ubuntu", true).await.unwrap().is_empty());
    }

    /// Requirement 15.9 after the process was killed: the end of the distribution
    /// ends what it left.
    #[tokio::test]
    async fn a_service_that_nobody_holds_any_more_is_named() {
        let (mut bench, _wsl) = Bench::in_wsl("d-killed").await;
        bench.add("web", &bench.app, "idleSeconds: 60").await;
        bench.start("web").await.unwrap();
        bench.openers = Openers { instead: Some(Opener::Resident(resident::Client::new(bench.store.clone()))) };
        assert!(bench.container("web").0);
        assert_eq!(rest(&bench.store, &bench.openers, "Ubuntu", true).await.unwrap(), ["web"]);
        // Nothing runs in one that is off, whatever is written down.
        assert!(rest(&bench.store, &bench.openers, "Ubuntu", false).await.unwrap().is_empty());
    }

    /// Row 18-11 and requirement 15.8.
    #[tokio::test]
    async fn a_look_does_not_reach_into_a_distribution() {
        let (bench, wsl) = Bench::in_wsl("d-asks").await;
        bench.engine.app(App::default());
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        bench.start("web").await.unwrap();
        client(web).await.unwrap();
        rest(&bench.store, &bench.openers, "Ubuntu", true).await.unwrap();
        wsl.turn("Ubuntu", false);
        wsl.asked.lock().unwrap().clear();
        let before = bench.engine.requests().len();
        let status = view::status(&bench.context("web"), &bench.openers, None).await.unwrap();
        let list = view::list(&bench.store, &bench.engines, &bench.openers).await.unwrap();
        for row in [&status, &list[0]] {
            assert_eq!((&row["state"], &row["wake"]["error"]), (&json!("asleep"), &json!("notChecked")), "{row}");
        }
        assert_eq!(status["warnings"].as_array().unwrap().len(), 1, "{status}");
        assert_eq!(bench.engine.requests().len(), before);
        for asked in wsl.asked.lock().unwrap().iter() {
            assert!(asked.starts_with("--list"), "{asked}");
        }
    }

    /// As on macOS and Linux, unless the answer could be taken for the end of a
    /// distribution (requirement 15.4).
    #[tokio::test]
    async fn a_delete_of_a_name_that_nobody_has_is_no_failure() {
        let (bench, wsl) = Bench::in_wsl("d-nobody").await;
        let delete = async |name: &str| {
            let request = crate::model::Request {
                words: vec!["vm".into(), "delete".into()],
                profile: Some(name.into()),
                yes: true,
                timeout: 60,
                ..Default::default()
            };
            let (store, engines, cancel) = (bench.store.clone(), bench.engines.clone(), CancellationToken::new());
            Box::pin(commands::answer(store, &engines, &bench.openers, &request, &cancel, None)).await
        };
        assert_eq!(delete("web").await.unwrap(), json!({"deleted": true}));
        let failure = delete("ubuntu").await.unwrap_err();
        assert_eq!((failure.code.as_str(), failure.message.contains("none is named Ubuntu")), ("notFound", true));
        wsl.fails(true);
        let answer = delete("ubuntu").await.unwrap();
        assert!(answer["warnings"][0].as_str().unwrap().contains("none was removed"), "{answer}");
        assert!(wsl.asked.lock().unwrap().iter().all(|asked| asked.starts_with("--list")));
        assert!(!bench.store.service("web").unwrap().dir().exists());
    }

    /// Requirement 15.4: the command is the service's, and says so.
    #[tokio::test]
    async fn a_distribution_that_came_later_is_told() {
        let (bench, wsl) = Bench::in_wsl("d-later").await;
        bench.add("ubuntu", &bench.app, "idleSeconds: 60").await;
        bench.start("ubuntu").await.unwrap();
        let row = commands::stop(&bench.context("ubuntu"), &bench.openers, &Default::default()).await.unwrap();
        assert_eq!(row["state"], "stopped");
        let warnings = row["warnings"].to_string();
        assert!(warnings.contains("Ubuntu") && warnings.contains("means the service"), "{warnings}");
        assert!(!wsl.asked.lock().unwrap().iter().any(|asked| asked.contains("--terminate")));
    }
}
