//! What `service-host` does, in a fake engine. The services are opened and asked
//! as the commands do it.
use super::*;
use crate::service::{
    address::Seen,
    fake_engine::{How, When},
    policy::identity::Object,
    store::TestHome,
    wake::bench::{Bench, HURRY, client, until},
};

fn named(name: &str) -> String {
    name.into()
}

fn open_ones(store: &Store) -> Vec<String> {
    listed(store).unwrap().open.into_keys().collect()
}

#[tokio::test]
async fn a_restart_of_the_computer_leaves_what_a_login_opens() {
    let home = TestHome::new("r-boot");
    home.add("web", TestHome::CONFIG);
    home.add("login", &TestHome::CONFIG.replace("cpus: 1\n", "cpus: 1\natLogin: true\n"));
    home.add("broken", "no definition");
    let store = &home.store;
    let all = |open: &mut BTreeMap<String, Opened>| {
        open.extend(["web", "login", "broken"].map(|name| (named(name), Opened { do_not_wake: name == "login" })));
    };
    change_list(store, all).await.unwrap();
    assert_eq!(open_ones(store), ["broken", "login", "web"]);
    assert!(clock::same_boot(&listed(store).unwrap().boot, &clock::boot().unwrap()));

    let before = OpenList { boot: "another".into(), ..listed(store).unwrap() };
    store.set_open_list(&before, &store.try_lock(LockName::OpenList).unwrap().unwrap()).unwrap();
    assert_eq!(open_ones(store), ["broken", "login"]);
    // As the first `vm start` afterwards.
    let list = change_list(store, |open| { open.insert(named("db"), Opened::default()); }).await.unwrap();
    assert_eq!(list.open.into_keys().collect::<Vec<_>>(), ["broken", "db", "login"]);
}

/// On Windows the text of a boot moves with the clock, and nothing has ended.
#[tokio::test]
async fn a_clock_that_is_set_closes_nothing() {
    let home = TestHome::new("r-clock");
    let store = &home.store;
    home.add("login", &TestHome::CONFIG.replace("cpus: 1\n", "cpus: 1\natLogin: true\n"));
    let all = |open: &mut BTreeMap<String, Opened>| {
        open.extend(["web", "login"].map(|name| (named(name), Opened::default())));
    };
    change_list(store, all).await.unwrap();
    let moved = || {
        let list = OpenList { boot: "another".into(), ..store.open_list().unwrap() };
        store.set_open_list(&list, &store.try_lock(LockName::OpenList).unwrap().unwrap()).unwrap();
    };
    moved();
    let process = store.try_lock(LockName::Host).unwrap().unwrap();
    assert_eq!(open_ones(store), ["login", "web"]);
    // The next command does not write it down as a restart either.
    change_list(store, |_| ()).await.unwrap();
    drop(process);
    assert_eq!(open_ones(store), ["login", "web"]);

    // The process begins after a restart, and holds the lock already.
    moved();
    let stop = CancellationToken::new();
    let host = Host::new(store.clone(), Engines::default(), driver::LIMITS);
    let process = tokio::spawn(host.serve(false, stop.clone()));
    until("it has begun", async || store.open_list().unwrap().boot != "another").await;
    assert_eq!(open_ones(store), ["login"]);
    stop.cancel();
    assert!(process.await.unwrap().unwrap());
}

/// Requirement 15.3: each question to the engine is a program in the
/// distribution, which keeps it on.
#[tokio::test]
async fn a_distribution_is_not_kept_on_to_look_for_its_engine() {
    let (bench, wsl) = Bench::in_wsl("r-dockerd").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.start("web").await.unwrap();
    drop(client(web).await.unwrap());
    // `systemctl stop docker`, while the distribution goes on.
    bench.engine.off(false);
    until("given up", async || bench.is_asleep("web").await).await;
    sleep(Duration::from_secs(1)).await;
    until("asleep", async || bench.is_asleep("web").await).await;
    let asked = || wsl.asked.lock().unwrap().len();
    let before = asked();
    sleep(AGAIN + Duration::from_secs(1)).await;
    assert_eq!(asked(), before);

    let row = crate::service::view::status(&bench.context("web"), &bench.openers, None).await.unwrap();
    assert_eq!(row["left"]["error"], "notChecked", "{row}");
    assert!(row["warnings"].to_string().contains("hamn does not ask an engine on Windows for this"), "{row}");
    // What comes next ends what was left.
    bench.engine.on();
    client(web).await.unwrap();
    assert_eq!(bench.container("web").1.len(), 2);
}

/// Requirement 13.21: Windows ends the process with the session of the user.
#[tokio::test]
async fn a_new_login_leaves_what_a_login_opens() {
    let home = TestHome::new("r-session");
    home.add("web", TestHome::CONFIG);
    home.add("login", &TestHome::CONFIG.replace("cpus: 1\n", "cpus: 1\natLogin: true\n"));
    home.add("broken", "no definition");
    let store = &home.store;
    let mut list = OpenList::default();
    list.open.extend(["web", "login", "broken"].map(|name| (named(name), Opened::default())));
    let comes = |list: &mut OpenList, session: Option<&str>| {
        logged_in_again(store, false, list, session.map(named)).unwrap();
        (list.open.keys().cloned().collect::<Vec<_>>().join(" "), list.session.clone())
    };
    let all = "broken login web";
    // One of a version that wrote none, the same again, and one that is not known.
    for session in [Some("1-20"), Some("1-20"), None] {
        assert_eq!(comes(&mut list, session), (named(all), Some(named("1-20"))));
    }
    // A command over ssh, while the process holds the addresses.
    let process = store.try_lock(LockName::Host).unwrap().unwrap();
    assert_eq!(comes(&mut list, Some("0-0")), (named(all), Some(named("1-20"))));
    drop(process);
    // The number of the session is used again.
    assert_eq!(comes(&mut list, Some("1-30")), (named("broken login"), Some(named("1-30"))));

    // The process of the new session has the lock itself when it begins.
    list.open.insert(named("web"), Opened::default());
    let _process = store.try_lock(LockName::Host).unwrap().unwrap();
    logged_in_again(store, true, &mut list, Some(named("1-40"))).unwrap();
    assert_eq!(list.open.into_keys().collect::<Vec<_>>(), ["broken", "login"]);
}

/// `service-host --login` on Windows.
#[tokio::test]
async fn a_login_takes_nothing_from_a_process_that_runs() {
    let home = TestHome::new("r-prune");
    home.add("web", TestHome::CONFIG);
    home.add("login", &TestHome::CONFIG.replace("cpus: 1\n", "cpus: 1\natLogin: true\n"));
    let store = &home.store;
    let all = |open: &mut BTreeMap<String, Opened>| {
        open.extend(["web", "login"].map(|name| (named(name), Opened::default())));
    };
    change_list(store, all).await.unwrap();
    let process = store.try_lock(LockName::Host).unwrap().unwrap();
    assert!(!starts_for_login(store).await.unwrap());
    assert_eq!(open_ones(store), ["login", "web"]);
    drop(process);
    // Of the login before, where a login has a name.
    let before = OpenList { session: clock::session().map(|_| named("another")), ..store.open_list().unwrap() };
    store.set_open_list(&before, &store.try_lock(LockName::OpenList).unwrap().unwrap()).unwrap();
    assert!(starts_for_login(store).await.unwrap());
    assert_eq!(open_ones(store), ["login"]);
}

/// The user starts a service while Windows starts what the login opens.
#[tokio::test]
async fn a_login_takes_nothing_from_a_process_that_begins_beside_it() {
    let home = TestHome::new("r-beside");
    home.add("web", TestHome::CONFIG);
    let store = &home.store;
    change_list(store, |open| { open.insert(named("web"), Opened::default()); }).await.unwrap();
    let held = store.try_lock(LockName::OpenList).unwrap().unwrap();
    let login = starts_for_login(store);
    tokio::pin!(login);
    assert!(futures_util::poll!(&mut login).is_pending(), "it waits for the list");
    let _process = store.try_lock(LockName::Host).unwrap().unwrap();
    drop(held);
    assert!(!login.await.unwrap());
    assert_eq!(open_ones(store), ["web"]);
}

/// `vm stop` of one command and `vm start` of another: the address is closed
/// before it is opened again, and one task has the service.
#[tokio::test]
async fn a_service_is_opened_after_it_was_closed() {
    let (bench, web) = Bench::on("r-turns").await;
    let _client = client(web).await.unwrap();
    let ask = |command| bench.host.command(command);
    let (halted, opened, again) = tokio::join!(
        ask(Command::Halt { service: named("web") }),
        ask(Command::Sync { service: named("web") }),
        ask(Command::Sync { service: named("web") }),
    );
    halted.unwrap();
    opened.unwrap();
    again.unwrap();
    client(web).await.unwrap();
    bench.stop("web").await.unwrap();
    assert!(client(web).await.is_err() && bench.busy().is_empty());
}

/// The engine does not say in time that the container has ended. Nobody
/// connects afterwards, and nobody asks for anything.
#[tokio::test]
async fn what_a_run_could_not_end_is_ended_without_a_connection() {
    let bench = Bench::within("r-unconfirmed", HURRY).await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.start("web").await.unwrap();
    let service = bench.store.service("web").unwrap();
    let id = service.holdings().unwrap().unwrap().containers["7"].id.clone();
    let stop = format!("POST /containers/{id}/stop");
    // Of the stop, and of the forced one.
    for nth in 1..=2 {
        bench.engine.fail(&stop, nth, When::Before, How::Hold);
    }
    let helper = service.names().name(&Object::InnerHelper);
    bench.docker("web").await.remove(&helper).await.unwrap();
    until("the run has given up", async || {
        bench.engine.requests().iter().filter(|one| one.starts_with(&stop)).count() > 1
    })
    .await;
    until("nothing runs", async || bench.busy().is_empty() && !bench.promised("web")).await;
    // Nothing of that run comes near the next one.
    let mut next = client(web).await.unwrap();
    bench.engine.release();
    let read = timeout(Duration::from_secs(2), tokio::io::AsyncReadExt::read_u8(&mut next)).await;
    assert!(read.is_err() && bench.container("web").0, "{read:?}");
}

#[tokio::test]
async fn a_task_that_broke_is_not_open_and_the_next_start_opens_it() {
    let (bench, web) = Bench::on("r-broke").await;
    bench.host.of("web", |open| open.task.abort()).unwrap();
    until("lost", async || bench.report("web").await.is_none()).await;
    let service = bench.store.service("web").unwrap();
    let opener = bench.openers.instead.as_ref().unwrap();
    assert!(matches!(opener.seen(service, &service.spec().unwrap().unwrap()).await.unwrap(), Seen::Lost(_)));
    bench.start("web").await.unwrap();
    client(web).await.unwrap();
}

/// On Windows the name of the folder decides whether it is one of a service.
#[tokio::test]
async fn an_open_service_is_closed_also_when_its_folder_is_renamed() {
    let (bench, _wsl) = Bench::in_wsl("r-renamed").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    bench.open("web").await;
    let folder = bench.store.service("web").unwrap().dir();
    std::fs::rename(&folder, folder.with_file_name("WEB")).unwrap();
    assert!(bench.store.service("web").is_err());
    bench.host.command(Command::Halt { service: named("web") }).await.unwrap();
    assert!(client(web).await.is_err());
}

/// Requirement 12.13.
#[tokio::test]
async fn a_failed_clean_up_says_no_secret() {
    let bench = Bench::new("r-cleaned").await;
    bench.add("web", &bench.app, "idleSeconds: 60").await;
    let service = bench.store.service("web").unwrap();
    let config = std::fs::read_to_string(service.dir().join("config.yaml")).unwrap();
    let config = config.replace("cpus: 1", "cpus: 1\nsecretEnv: [KEY]");
    service.set_config(&config.replace("  rootDisk", "  secrets: {KEY: \"hunter2\"}\n  rootDisk")).unwrap();
    bench.engine.fail("GET /", 1, When::Before, How::Status(500, "no hunter2 today"));
    let failure = cleaned(&bench.context("web")).await.unwrap_err();
    assert!(failure.message.contains("today") && !failure.message.contains("hunter2"), "{}", failure.message);
}

/// The address was busy, and the command that closed the service was killed
/// before it said so.
#[tokio::test]
async fn a_closed_service_is_not_opened_later() {
    let bench = Bench::new("r-later").await;
    let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
    let is_open = async || {
        let busy = Err(Failure::new("operationFailed", "busy"));
        bench.host.open.lock().unwrap().insert(named("web"), busy);
        bench.host.clone().take_later("web").await;
        client(web).await.is_ok()
    };
    // Another one keeps the process.
    change_list(&bench.store, |open| { open.insert(named("db"), Opened::default()); }).await.unwrap();
    assert!(!is_open().await);
    change_list(&bench.store, |open| { open.insert(named("web"), Opened::default()); }).await.unwrap();
    assert!(is_open().await);
}

/// Requirement 5.6.
#[tokio::test]
async fn a_list_closes_what_has_no_service() {
    let (bench, web) = Bench::on("r-sweep").await;
    let db = bench.add("db", &bench.app, "idleSeconds: 60").await;
    bench.open("db").await;
    bench.openers.sweep(&bench.store).await.unwrap();
    assert_eq!(open_ones(&bench.store), ["db", "web"]);
    bench.store.service("db").unwrap().set_deleted(true).unwrap();
    let held = bench.store.try_lock(LockName::Lifecycle(named("db"))).unwrap().unwrap();
    bench.openers.sweep(&bench.store).await.unwrap();
    assert_eq!(open_ones(&bench.store), ["db", "web"], "a registration or a deletion has it");
    drop(held);
    bench.openers.sweep(&bench.store).await.unwrap();
    assert_eq!(open_ones(&bench.store), ["web"]);
    assert!(client(db).await.is_err());
    client(web).await.unwrap();
}

/// Through the socket, whose Windows half is not there yet. A process of its own
/// is a runtime of its own here, and a runtime that is dropped is a process that
/// is killed.
mod process {
    use super::*;
    use crate::service::{
        address::{Opener, Openers},
        fake_engine::App,
        view,
    };
    use tokio::runtime::Runtime;

    /// `hamn service-host` of this home, whenever the open list has something.
    struct Process {
        runtime: Option<Runtime>,
        /// SIGTERM.
        stop: CancellationToken,
    }
    impl Process {
        fn begin(bench: &Bench) -> Self {
            let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
            let stop = CancellationToken::new();
            let (store, engines, limits, until) =
                (bench.store.clone(), bench.engine.engines(), bench.host.limits, stop.clone());
            runtime.spawn(async move {
                while !until.is_cancelled() {
                    if !listed(&store).unwrap().open.is_empty() {
                        let host = Host::new(store.clone(), engines.clone(), limits);
                        assert!(host.serve(false, until.clone()).await.unwrap());
                    }
                    sleep(Duration::from_millis(5)).await;
                }
            });
            Self { runtime: Some(runtime), stop }
        }
        /// Waits for all of its tasks: the lock alone can be free before the
        /// addresses are.
        async fn killed(mut self, store: &Store) {
            let runtime = self.runtime.take().unwrap();
            tokio::task::spawn_blocking(move || runtime.shutdown_timeout(Duration::from_secs(20))).await.unwrap();
            assert!(!runs(store));
        }
    }
    impl Drop for Process {
        fn drop(&mut self) {
            if let Some(runtime) = self.runtime.take() {
                runtime.shutdown_background();
            }
        }
    }
    fn runs(store: &Store) -> bool {
        store.try_lock(LockName::Host).unwrap().is_none()
    }
    #[cfg(unix)]
    const NOTHING_OPEN: &str = "/usr/bin/true";
    /// It reads commands, of which there are none.
    #[cfg(windows)]
    const NOTHING_OPEN: &str = r"C:\Windows\System32\cmd.exe";
    /// The commands of this bench ask a process. The one that they start ends at
    /// once with 0, as one does that finds nothing open.
    async fn bench(label: &str, ready_ms: u64) -> Bench {
        let mut bench = Bench::within(label, ready_ms).await;
        let mut client = Client::new(bench.store.clone());
        client.program = NOTHING_OPEN.into();
        bench.openers = Openers { instead: Some(Opener::Resident(client)) };
        bench
    }
    async fn state(bench: &Bench, name: &str) -> (String, String) {
        let row = view::status(&bench.context(name), &bench.openers, None).await.unwrap();
        (row["state"].as_str().unwrap().into(), row["reason"].as_str().unwrap_or_default().into())
    }
    /// Row 17-11: with nothing of systemd, through the socket.
    #[tokio::test]
    async fn wake_sleep_stop() {
        let bench = bench("r-flow", driver::LIMITS.ready_ms).await;
        let web = bench.add("web", &bench.app, "idleSeconds: 10").await;
        let _process = Process::begin(&bench);
        let started = bench.start("web").await.unwrap();
        assert!(started.warnings.iter().any(|warning| warning.contains("service-host")), "{:?}", started.warnings);
        drop(client(web).await.unwrap());
        assert_eq!(state(&bench, "web").await.0, "running");
        until("asleep", async || state(&bench, "web").await.0 == "asleep").await;
        assert!(bench.busy().is_empty());
        let _client = client(web).await.unwrap();
        assert_eq!(bench.container("web").1.len(), 2);

        bench.stop("web").await.unwrap();
        assert!(client(web).await.is_err() && bench.busy().is_empty() && open_ones(&bench.store).is_empty());
        assert_eq!(state(&bench, "web").await.0, "stopped");
        until("the process has ended", async || !runs(&bench.store)).await;
        assert!(Door::enter(&channel(&bench.store)).await.is_err());
        #[cfg(unix)]
        assert!(!channel(&bench.store).exists());
    }

    /// Row 17-12, and that one which hangs is not taken for none.
    #[tokio::test]
    async fn closed_is_said() {
        let bench = bench("r-closed", driver::LIMITS.ready_ms).await;
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        let process = Process::begin(&bench);
        bench.start("web").await.unwrap();
        process.killed(&bench.store).await;
        let (word, reason) = state(&bench, "web").await;
        assert!(word == "closed" && reason.contains("service-host") && reason.contains("vm start"), "{word}: {reason}");

        let hangs = bench.store.try_lock(LockName::Host).unwrap().unwrap();
        let failure = bench.stop("web").await.unwrap_err();
        assert!(failure.message.contains("does not answer"), "{}", failure.message);
        drop(hangs);

        // The first one after a kill, without a process before it.
        let _process = Process::begin(&bench);
        bench.start("web").await.unwrap();
        client(web).await.unwrap();
        assert_eq!(state(&bench, "web").await.0, "running");
    }

    /// It may hold the address, and `vm start` does not open a closed one then.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_process_that_answers_nothing_is_not_one_that_has_ended() {
        use crate::service::address::Run;
        let home = TestHome::new("r-deaf");
        home.add("web", TestHome::CONFIG);
        let store = &home.store;
        change_list(store, |open| { open.insert(named("web"), Opened::default()); }).await.unwrap();
        let _life = store.try_lock(LockName::Host).unwrap().unwrap();
        let door = tokio::net::UnixListener::bind(channel(store)).unwrap();
        let process = tokio::spawn(async move {
            loop {
                drop(door.accept().await);
            }
        });
        let service = store.service("web").unwrap();
        let opener = Opener::Resident(Client::new(store.clone()));
        let seen = opener.seen(service, &service.spec().unwrap().unwrap()).await;
        process.abort();
        // A busy computer is still asking when the time of a look is over.
        assert!(matches!(seen, Err(_) | Ok(Seen::Open(Run::Silent))));
    }

    /// Row 17-13.
    #[tokio::test]
    async fn opens_what_counts() {
        let bench = bench("r-counts", driver::LIMITS.ready_ms).await;
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        let db = bench.add("db", &bench.app, "idleSeconds: 60").await;
        let bad = bench.add("bad", &bench.app, "idleSeconds: 60").await;
        let process = Process::begin(&bench);
        for name in ["web", "bad"] {
            bench.start(name).await.unwrap();
        }
        process.killed(&bench.store).await;
        // Another program has the address since, and nobody else pays for it.
        let taken = std::net::TcpListener::bind(bad).unwrap();
        let process = Process::begin(&bench);
        bench.start("db").await.unwrap();
        for address in [web, db] {
            client(address).await.unwrap();
        }
        let (word, reason) = state(&bench, "bad").await;
        assert!(word == "closed" && reason.contains("cannot open the address of bad"), "{word}: {reason}");
        let failure = bench.start("bad").await.err().unwrap();
        assert!(failure.message.contains("cannot open the address of bad"), "{}", failure.message);
        assert_eq!(open_ones(&bench.store), ["db", "web"], "a start that fails leaves no address");
        drop(taken);
        bench.start("bad").await.unwrap();
        client(bad).await.unwrap();
        process.killed(&bench.store).await;
    }

    /// `service-host --login`.
    #[tokio::test]
    async fn a_login_opens_what_has_at_login() {
        let home = TestHome::new("r-login");
        let store = &home.store;
        home.add("login", &TestHome::CONFIG.replace("cpus: 1\n", "cpus: 1\natLogin: true\n"));
        home.add("broken", "no definition");
        let all = |open: &mut BTreeMap<String, Opened>| {
            open.extend(["web", "login", "broken"].map(|name| (named(name), Opened::default())));
        };
        change_list(store, all).await.unwrap();
        let host = Host::new(store.clone(), Engines::default(), driver::LIMITS);
        let (stop, broken) = (CancellationToken::new(), Command::Status { service: named("broken") });
        let process = tokio::spawn(host.serve(true, stop.clone()));
        let mut client = Client::new(store.clone());
        client.program = NOTHING_OPEN.into();
        client.ask(true, Command::Status { service: named("login") }).await.unwrap().unwrap();
        client.ask(true, broken).await.unwrap_err();
        assert_eq!(open_ones(store), ["broken", "login"]);
        stop.cancel();
        assert!(process.await.unwrap().unwrap());
        assert_eq!(open_ones(store), ["broken", "login"], "it was told to end, and not to close them");
    }

    async fn left_behind(label: &str, app: App) -> (Bench, std::net::SocketAddr) {
        let bench = bench(label, driver::LIMITS.ready_ms).await;
        bench.engine.app(app);
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        let process = Process::begin(&bench);
        bench.start("web").await.unwrap();
        process.killed(&bench.store).await;
        assert!(bench.container("web").0 && bench.promised("web"));
        (bench, web)
    }
    async fn ends_without_a_connection(bench: &Bench) {
        until("off", async || bench.busy().is_empty() && !bench.promised("web")).await;
        assert_eq!(bench.container("web").1.len(), 1);
    }

    /// Row 17-26.
    #[tokio::test]
    async fn cleans_at_start() {
        let (bench, web) = left_behind("r-cleans", App::default()).await;
        let _process = Process::begin(&bench);
        ends_without_a_connection(&bench).await;
        until("asleep", async || state(&bench, "web").await.0 == "asleep").await;
        let log = bench.store.service("web").unwrap().dir().join("logs/service.log");
        assert!(std::fs::read_to_string(log).unwrap().contains("output was not received"));
        client(web).await.unwrap();
    }

    #[tokio::test]
    async fn cleans_what_cannot_be_opened_again() {
        let (bench, web) = left_behind("r-taken", App::default()).await;
        let _taken = std::net::TcpListener::bind(web).unwrap();
        let _process = Process::begin(&bench);
        ends_without_a_connection(&bench).await;
        assert_eq!(state(&bench, "web").await.0, "closed");

        let (bench, _) = left_behind("r-unread", App::default()).await;
        bench.store.service("web").unwrap().set_config("no definition").unwrap();
        let _process = Process::begin(&bench);
        until("off", async || bench.busy().is_empty() && !bench.promised("web")).await;
    }

    /// Another program, or the last connection of the process before, has it for
    /// a while.
    #[tokio::test]
    async fn opens_an_address_that_was_busy() {
        let (bench, web) = left_behind("r-busy", App::default()).await;
        let taken = std::net::TcpListener::bind(web).unwrap();
        let _process = Process::begin(&bench);
        until("it was tried", async || state(&bench, "web").await.1.contains("cannot open the address")).await;
        drop(taken);
        until("open", async || state(&bench, "web").await.0 == "asleep").await;
        client(web).await.unwrap();
        bench.stop("web").await.unwrap();
        assert!(client(web).await.is_err());
    }

    /// Both went off together, and the engine comes back with the container.
    #[tokio::test]
    async fn cleans_when_the_engine_is_back() {
        let (bench, _) = left_behind("r-engine", App::default()).await;
        bench.engine.off(false);
        let _process = Process::begin(&bench);
        until("asleep", async || state(&bench, "web").await.0 == "asleep").await;
        sleep(Duration::from_millis(300)).await;
        bench.engine.on();
        ends_without_a_connection(&bench).await;
        // The last that the process writes. The folder can go then.
        let log = bench.store.service("web").unwrap().dir().join("logs/service.log");
        let is_told = async || std::fs::read_to_string(&log).is_ok_and(|log| log.contains("output was not received"));
        until("its log says so", is_told).await;
    }

    /// `answered` gives up on a service that sleeps, from 5 s on.
    #[tokio::test]
    async fn a_start_waits_for_what_an_earlier_process_left() {
        let app = App { obeys_term: false, ..App::default() };
        let (bench, web) = left_behind("r-slow", app).await;
        let _process = Process::begin(&bench);
        bench.start("web").await.unwrap();
        client(web).await.unwrap();
        assert_eq!(bench.container("web").1.len(), 2);
    }

    /// Requirement 13.11: the process was killed, and its service runs on.
    #[tokio::test]
    async fn a_status_tells_what_a_killed_process_left() {
        for engine_is_on in [true, false] {
            let (bench, _) = left_behind(&format!("r-told-{engine_is_on}"), App::default()).await;
            let name = bench.engine.snapshot().containers.into_keys().find(|name| name.contains(".service.")).unwrap();
            if !engine_is_on {
                bench.engine.off(false);
            }
            let row = view::status(&bench.context("web"), &bench.openers, None).await.unwrap();
            assert_eq!(row["state"], "closed");
            // On Windows no engine is asked, on or off: `admission::outlook`.
            let told = match engine_is_on {
                _ if cfg!(windows) => "not ask an engine on Windows for this; vm stop --profile web ends what runs",
                true => name.as_str(),
                false => "was not checked",
            };
            assert!(row["warnings"].to_string().contains(told), "{row}");
            assert!(!row["warnings"].to_string().contains("keeps this address open"), "{row}");
        }
    }

    /// Row 18-16: `vm stop <distribution>` has written the entry, and tells it.
    #[tokio::test]
    async fn do_not_wake() {
        let bench = bench("r-rest", driver::LIMITS.ready_ms).await;
        let web = bench.add("web", &bench.app, "").await;
        let process = Process::begin(&bench);
        bench.start("web").await.unwrap();
        change_list(&bench.store, |open| open.get_mut("web").unwrap().do_not_wake = true).await.unwrap();
        Client::new(bench.store.clone()).ask(false, Command::Sync { service: named("web") }).await.unwrap().unwrap();
        until("off", async || !bench.container("web").0).await;
        let stays_off = async || {
            until("asleep", async || state(&bench, "web").await.0 == "asleep").await;
            sleep(Duration::from_secs(1)).await;
            assert_eq!(bench.container("web").1.len(), 1);
        };
        stays_off().await;
        process.killed(&bench.store).await;
        let _process = Process::begin(&bench);
        stays_off().await;
        client(web).await.unwrap();
        assert!(!listed(&bench.store).unwrap().open["web"].do_not_wake);
    }

    /// `vm stop <distribution>` has written the entry and not told it yet, while
    /// the process still ends what an earlier one left.
    #[tokio::test]
    async fn a_service_that_rests_is_not_started_by_itself() {
        let bench = bench("r-again", driver::LIMITS.ready_ms).await;
        let web = bench.add("web", &bench.app, "").await;
        let process = Process::begin(&bench);
        bench.start("web").await.unwrap();
        process.killed(&bench.store).await;
        let id = bench.store.service("web").unwrap().holdings().unwrap().unwrap().containers["7"].id.clone();
        let stop = format!("POST /containers/{id}/stop");
        bench.engine.fail(&stop, 1, When::Before, How::Hold);
        let _process = Process::begin(&bench);
        until("it ends the earlier run", async || bench.engine.requests().iter().any(|one| one.starts_with(&stop))).await;
        change_list(&bench.store, |open| open.get_mut("web").unwrap().do_not_wake = true).await.unwrap();
        bench.engine.release();
        until("off", async || !bench.container("web").0).await;
        sleep(Duration::from_secs(2)).await;
        assert_eq!((state(&bench, "web").await.0, bench.container("web").1.len()), (named("asleep"), 1));
        assert!(listed(&bench.store).unwrap().open["web"].do_not_wake);
        client(web).await.unwrap();
        assert!(!listed(&bench.store).unwrap().open["web"].do_not_wake);
    }

    /// The command took the last entry away and was killed before it said so.
    #[tokio::test]
    async fn a_process_without_an_address_ends_untold() {
        ends_untold("r-untold", Command::Halt { service: named("web") }, true).await;
    }
    #[tokio::test]
    async fn a_process_with_an_address_that_it_could_not_open_ends_untold() {
        ends_untold("r-unopened", Command::Sync { service: named("web") }, false).await;
    }
    async fn ends_untold(label: &str, last: Command, is_done: bool) {
        let home = TestHome::new(label);
        let store = &home.store;
        home.add("web", "no definition");
        change_list(store, |open| { open.insert(named("web"), Opened::default()); }).await.unwrap();
        let host = Host::new(store.clone(), Engines::default(), driver::LIMITS);
        let process = tokio::spawn(host.serve(false, CancellationToken::new()));
        let mut client = Client::new(store.clone());
        client.program = NOTHING_OPEN.into();
        assert_eq!(client.ask(true, last).await.is_ok(), is_done);
        change_list(store, |open| open.clear()).await.unwrap();
        assert!(timeout(AGAIN + Duration::from_secs(10), process).await.expect("it stays").unwrap().unwrap());
    }

    /// One is told to end while it runs a service, and the next one is there
    /// already: nothing is on, the address is not lost, and one process is left.
    #[tokio::test]
    async fn a_process_that_is_told_to_end_ends_its_runs_and_keeps_the_list() {
        let bench = bench("r-term", driver::LIMITS.ready_ms).await;
        let web = bench.add("web", &bench.app, "idleSeconds: 60").await;
        let process = Process::begin(&bench);
        bench.start("web").await.unwrap();
        let _client = client(web).await.unwrap();
        let another = || Host::new(bench.store.clone(), bench.engine.engines(), bench.host.limits);
        assert!(!another().serve(false, CancellationToken::new()).await.unwrap(), "two of them");
        client(web).await.unwrap();

        process.stop.cancel();
        until("the process has ended", async || !runs(&bench.store)).await;
        assert!(bench.busy().is_empty() && !bench.promised("web"));
        assert_eq!((open_ones(&bench.store), state(&bench, "web").await.0), (vec![named("web")], named("closed")));
    }

    /// The last service is stopped while another one starts: the process ends or
    /// stays, and the start does not fail with it.
    #[tokio::test]
    async fn a_start_does_not_meet_the_end_of_the_process() {
        let bench = bench("r-last", driver::LIMITS.ready_ms).await;
        let services = [bench.add("web", &bench.app, "idleSeconds: 60").await, bench.add("db", &bench.app, "idleSeconds: 60").await];
        let _process = Process::begin(&bench);
        let names = ["web", "db"];
        bench.start(names[0]).await.unwrap();
        for round in 0..12 {
            let (last, next) = (round % 2, (round + 1) % 2);
            let start = async {
                sleep(Duration::from_millis(round as u64 * 7)).await;
                bench.start(names[next]).await
            };
            let (stopped, started) = tokio::join!(bench.stop(names[last]), start);
            stopped.unwrap();
            started.unwrap();
            client(services[next]).await.unwrap();
            assert!(client(services[last]).await.is_err());
            assert_eq!(open_ones(&bench.store), [names[next]]);
        }
    }

    /// `web` runs in this process and connects to `db`, and since its start there
    /// is a systemd user manager. A `vm start` leaves `web` where it is, so `db` has
    /// to stay too: neither kind reaches a service of the other.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_service_that_runs_keeps_its_targets_beside_it() {
        let mut bench = bench("r-pair", driver::LIMITS.ready_ms).await;
        let db = bench.add("db", &bench.app, "idleSeconds: 60").await;
        let web = bench.add("web", &bench.app, "idleSeconds: 60\nconnects: [db]").await;
        let _process = Process::begin(&bench);
        bench.start("web").await.unwrap();
        let mut clients = [client(web).await.unwrap(), client(db).await.unwrap()];
        let systemd = crate::service::systemd::tests::Fake::new("r-pair-units", TestHome::CONFIG);
        bench.openers = Openers { instead: Some(Opener::Systemd(systemd.manager.clone())) };

        let started = bench.start("web").await.unwrap();
        assert_eq!(started.targets, [(named("db"), "unchanged", None)]);
        assert!(!started.launched && systemd.files().is_empty(), "{:?}", systemd.files());
        for client in &mut clients {
            tokio::io::AsyncWriteExt::write_all(client, b"ping").await.unwrap();
            assert_eq!(tokio::io::AsyncReadExt::read_u8(client).await.unwrap(), b'p');
        }
    }

    /// A process of the program before an upgrade goes on.
    #[tokio::test]
    async fn a_start_tells_that_the_process_is_an_older_one() {
        let home = TestHome::new("r-older");
        home.add("web", TestHome::CONFIG);
        let store = &home.store;
        let remarks = async || {
            let client = Client::new(store.clone());
            Opener::Resident(client).remarks(store.service("web").unwrap()).await
        };
        let _life = store.try_lock(LockName::Host).unwrap().unwrap();
        for (program, count) in [("0.0.1", 2), (crate::platform::version(), 1)] {
            let door = Door::open(&channel(store)).unwrap();
            let report = move |_| async move {
                Ok(serde_json::to_value(driver::Report { program: program.into(), ..Default::default() }).unwrap())
            };
            let shut = CancellationToken::new();
            let process = tokio::spawn(answers(door, 1, shut.clone(), report));
            let remarks = remarks().await;
            assert_eq!(remarks.len(), count, "{remarks:?}");
            assert_eq!(remarks.last().unwrap().contains("0.0.1"), count == 2, "{remarks:?}");
            shut.cancel();
            process.await.unwrap();
        }
    }

    /// A folder in which no socket can be made is named, and no process is started
    /// or waited for.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_home_with_a_long_path_is_told() {
        let home = TestHome::new("r-long");
        let root = home.store.root.join("a".repeat(100));
        // Makes the folder above it.
        drop(home.store.try_lock(LockName::Host).unwrap());
        let store = Arc::new(Store { root, home: home.store.home.clone(), system: home.store.system });
        let client = Client::new(store.clone());
        assert!(client.ask(false, Command::Halt { service: named("web") }).await.unwrap().is_none());
        let host = Host::new(store, crate::service::fake_engine::FakeEngine::start().await.engines(), driver::LIMITS);
        let failure = host.serve(false, CancellationToken::new()).await.unwrap_err();
        assert!(failure.message.contains(".service-host.sock"), "{}", failure.message);
        let begun = Instant::now();
        let failure = client.ask(true, Command::Halt { service: named("web") }).await.unwrap_err();
        assert!(failure.message.contains(".service-host.sock"), "{}", failure.message);
        assert!(begun.elapsed() < REACH);
    }
}
