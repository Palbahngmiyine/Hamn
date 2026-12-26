//! Drives `policy::Machine` for one service: its outputs become steps of
//! `wake`, and what happens becomes its events. Used by `hamn service-run` (one
//! service, the sockets of systemd) and by the resident process (one task for
//! each service). Decides nothing that the machine decides.
//!
//! One event at a time. A step runs in a task and answers with its number; the
//! answer of a step that was given up is dropped. Nothing that sends to the
//! driver is ever awaited by it, except a step that was told to end.
use super::{
    admission, clock,
    listener::{Incoming, Listener},
    mesh,
    mux::Refusal,
    output,
    policy::{
        Action, Event, EventType, FailureReason, Listening, Machine, MachineLimits, Outcome as Answered, Output, State,
    },
    relay::{self, Relay},
    spec::Protocol,
    store::{LockName, Outcome, Record, Start},
    switch,
    wake::{self, Context, Prepared, Ready, Watched},
};
use crate::{model::Result, platform, private_files::Lock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::VecDeque, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};
use tokio_util::{
    sync::CancellationToken,
    task::{AbortOnDropHandle, TaskTracker},
};

/// Below TimeoutStopSec=30 together: 10 s grace, 3 s for the clients, 2 s for
/// the output and 3 s for the helpers; then a kill and its confirmation.
pub const LIMITS: MachineLimits =
    MachineLimits { lock_wait_ms: 30_000, ready_ms: 60_000, stop_ms: 18_000, force_stop_ms: 8_000, hold_ms: 10_000 };

/// For a probe that was given up. An engine that takes longer to make one leaves
/// it to the next `clean`; TimeoutStopSec=30 is over soon after.
const MAKING: Duration = Duration::from_secs(20);
/// For all that wait when an attempt has failed. Who still waits then is the next
/// CONNECTION_WAITING.
const REFUSING: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// Unused, or refused or failed and nobody asked again.
    Over,
    /// `stop` fired.
    Stopped,
    /// Something may still run; the on-record stays.
    Unconfirmed,
}

/// What a run tells while it exists. The relay is there from START_VM on, so
/// that waiting connections to targets are seen while the service starts.
#[derive(Clone, Default)]
pub struct Status {
    /// `starting` from the wait for the lock on, `running`, `stopping`; ""
    /// between two runs and while a failure is held.
    pub state: &'static str,
    /// Of the `vm start` that this run read at its beginning.
    pub token: Option<String>,
    /// `Spec::version` of what it prepared.
    pub version: Option<String>,
    pub ready_since_ms: Option<i64>,
    pub relay: Option<Arc<Relay>>,
}
/// The same as the answer to `status`, by `service-run` and `service-host`.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub state: String,
    pub token: Option<String>,
    pub version: Option<String>,
    pub ready_since_ms: Option<i64>,
    pub counts: Option<relay::Counts>,
    /// Of the program that runs it.
    pub program: String,
}
pub async fn report(status: &Status) -> Report {
    Report {
        state: status.state.into(),
        token: status.token.clone(),
        version: status.version.clone(),
        ready_since_ms: status.ready_since_ms,
        counts: match &status.relay {
            Some(relay) => Some(relay.counts().await),
            None => None,
        },
        program: platform::version().into(),
    }
}

enum Done {
    Locked(Result<Lock>),
    Prepared(Result<Ready>),
    Admitted(Result<std::result::Result<admission::Promise, Value>>),
    Started(Result<AbortOnDropHandle<()>>),
    Connected(Result<()>),
    /// With the open ports when it never answered.
    Off(Vec<u16>),
    /// The engine is gone, and `stop` fired: nobody waits for it.
    GivenUp,
}
/// The number is that of the step or of the START_VM it belongs to.
enum Happened {
    Step(u64, Done),
    Relay(u64, relay::Event),
    Watched(u64, Watched),
}

struct Driver<'a> {
    context: Context,
    listener: &'a mut Listener,
    status: &'a watch::Sender<Status>,
    sender: mpsc::UnboundedSender<Happened>,
    queue: VecDeque<Event>,
    /// Of the step whose answer counts, and its way out.
    step: u64,
    running: Option<(CancellationToken, JoinHandle<()>)>,
    lock: Option<Lock>,
    prepared: Option<Arc<Prepared>>,
    /// Instead of `prepared`. The machine hears of it as the answer to ADMIT.
    refused: Option<Value>,
    promise: Option<admission::Promise>,
    /// From START_VM to RELEASE_VM; the steps borrow it. A step that is given up
    /// must not take the open connections with it: the machine waits for the end
    /// of each.
    relay: Option<Arc<Relay>>,
    /// Of `wake::start`; whatever ends the run ends it too.
    output: output::Shared,
    /// From GUEST_CONNECTED until the service is told to stop.
    on: bool,
    /// Since when, milliseconds since 1970.
    ready: Option<i64>,
    /// The number of the START_VM, for its `Watched`.
    run: u64,
    /// Waits for the end of the service. Until RELEASE_VM.
    watch: Option<AbortOnDropHandle<()>>,
    /// An end that was seen before `Started` was.
    early: Option<Watched>,
    outcome: Outcome,
    /// Failure answers on their way to clients.
    refusals: TaskTracker,
    /// Failures in a row and the time of the last, as the file has them.
    history: (u32, Option<i64>),
    judged_ms: Option<i64>,
    stop: CancellationToken,
    exit: bool,
    given_up: bool,
}

/// From START to EXIT. `stop`: SIGTERM, or the resident process closes the
/// address. The caller holds no lock. `token` of service-start.json is read at
/// the beginning and answered in service-result.json. Never dropped by its
/// caller, and never returns early: a record that cannot be written is said on
/// standard error and the run goes on.
pub async fn run(
    context: Context,
    listener: &mut Listener,
    limits: &MachineLimits,
    status: &watch::Sender<Status>,
    stop: &CancellationToken,
) -> End {
    let mut machine = Machine::new(Some(limits)).expect("memory for one machine");
    let (sender, mut happened) = mpsc::unbounded_channel();
    let mut driver = Driver {
        context,
        listener,
        status,
        sender,
        queue: VecDeque::from([EventType::Start.into()]),
        step: 0,
        running: None,
        lock: None,
        prepared: None,
        refused: None,
        promise: None,
        relay: None,
        output: output::Shared::default(),
        on: false,
        ready: None,
        run: 0,
        watch: None,
        early: None,
        outcome: Outcome::default(),
        refusals: TaskTracker::new(),
        history: (0, None),
        judged_ms: None,
        stop: stop.clone(),
        exit: false,
        given_up: false,
    };
    driver.outcome.token =
        driver.context.service().read::<Start>(Record::Start).ok().flatten().map(|start| start.token);
    // A `vm start` begins without a history, once: the record of one that was
    // killed stays, and its token is in the outcome then.
    if let Ok(Some(last)) = driver.context.service().read::<Outcome>(Record::Outcome) {
        driver.judged_ms = last.judged_ms;
        if driver.outcome.token.is_none() || driver.outcome.token == last.token {
            driver.history = (last.failures, last.last_failure_ms);
        }
    }
    let (mut listen, mut deadline, mut stopping, mut released) = (Listening::Leave, None, false, true);
    let mut open = 0;
    loop {
        while let Some(event) = driver.queue.pop_front() {
            let ended = event.kind == EventType::GuestExited;
            let output = machine.step(event, clock::now());
            for action in &output.actions {
                released = match action {
                    Action::StartVm => false,
                    Action::ReleaseVm => true,
                    _ => released,
                };
                driver.act(*action, &output).await;
            }
            // The machine asks for nothing then: a guest would power off by
            // itself. Here the helpers are still there.
            if ended && output.state == State::Stopping && output.actions.is_empty() {
                driver.give_up().await;
                driver.turn_off();
            }
            driver.show(output.state);
            (listen, deadline, open) = (output.listen, output.deadline, output.open_connections);
        }
        if driver.given_up || driver.exit && open == 0 {
            if driver.exit {
                // The process can end with this run, and an answer with it. After
                // a hold all have gone long ago; a `vm stop` waits for them a second.
                driver.refusals.close();
                let _ = tokio::time::timeout(Duration::from_secs(1), driver.refusals.wait()).await;
            }
            // In a process that lives on, a step would go on to end what the next
            // run starts.
            driver.give_up().await;
            if driver.given_up || !released {
                output::finish(&driver.output).await;
                return End::Unconfirmed;
            }
            return if stopping { End::Stopped } else { End::Over };
        }
        tokio::select! {
            biased;
            _ = stop.cancelled(), if !stopping => { stopping = true; driver.queue.push_back(EventType::Stop.into()); }
            Some(what) = happened.recv() => driver.take(what),
            _ = clock::reached(deadline) => driver.queue.push_back(EventType::Timer.into()),
            next = driver.listener.next(listen) => match next {
                Some(incoming) => driver.forward(incoming),
                None => { listen = Listening::Leave; driver.queue.push_back(EventType::ConnectionWaiting.into()) }
            },
        }
    }
}

impl Driver<'_> {
    fn begin<F: Future<Output = Done> + Send + 'static>(&mut self, work: F) {
        self.step += 1;
        let (step, sender, cancel) = (self.step, self.sender.clone(), CancellationToken::new());
        let ended = cancel.clone();
        let task = tokio::spawn(async move {
            tokio::select! { biased; _ = ended.cancelled() => {}, done = work => { let _ = sender.send(Happened::Step(step, done)); } }
        });
        self.running = Some((cancel, task));
    }
    /// Gives the running step up and waits until it holds nothing any more.
    async fn give_up(&mut self) {
        self.step += 1;
        if let Some((cancel, task)) = self.running.take() {
            cancel.cancel();
            let _ = task.await;
        }
    }
    async fn act(&mut self, action: Action, output: &Output) {
        let context = self.context.clone();
        match action {
            Action::AcquireLock => self.begin(async move {
                Done::Locked(
                    context
                        .store
                        .lock(
                            LockName::Lifecycle(context.name.clone()),
                            Duration::from_secs(60),
                            &CancellationToken::new(),
                        )
                        .await,
                )
            }),
            Action::ReleaseLock => {
                if self.relay.is_none() {
                    self.give_up().await;
                    self.promise = None;
                    // Who has the lock next finds no probe that is still made.
                    let _ = tokio::time::timeout(MAKING, wake::made(&context)).await;
                }
                self.lock = None;
            }
            Action::Prepare => {
                // That of an earlier attempt, which the machine may not have asked for.
                self.refused = None;
                self.begin(async move { Done::Prepared(wake::prepare(&context).await) })
            }
            Action::Admit if self.refused.is_some() => {
                let refusal = self.refused.take().expect("just seen");
                self.begin(async move { Done::Admitted(Ok(Err(refusal))) })
            }
            Action::Admit => {
                let prepared = self.prepared.clone().expect("PREPARED came first");
                self.begin(async move { Done::Admitted(wake::admit(&context, &prepared).await) })
            }
            Action::StartVm => {
                let (prepared, promise) = (
                    self.prepared.clone().expect("PREPARED came first"),
                    self.promise.take().expect("ADMITTED came first"),
                );
                self.run = self.step + 1;
                self.early = None;
                let run = self.run;
                let (events, watched) = (self.sender.clone(), self.sender.clone());
                let settings = relay::Settings {
                    name: context.name.clone(),
                    targets: prepared.spec.connects.clone(),
                    protocol: prepared.spec.protocol,
                    mesh: context.mesh.clone(),
                };
                let relay = Arc::new(Relay::new(settings, move |event| {
                    let _ = events.send(Happened::Relay(run, event));
                }));
                self.relay = Some(relay.clone());
                let output = self.output.clone();
                self.begin(async move {
                    Done::Started(
                        wake::start(&context, &prepared, promise, &relay, &output, move |what| {
                            let _ = watched.send(Happened::Watched(run, what));
                        })
                        .await,
                    )
                })
            }
            Action::ConfigureGuest => {
                let (prepared, relay) =
                    (self.prepared.clone().expect("prepared"), self.relay.clone().expect("START_VM came first"));
                self.begin(async move { Done::Connected(wake::connect(&context, &prepared, &relay).await) })
            }
            Action::StopGuest => {
                self.give_up().await;
                self.turn_off()
            }
            Action::ForceStop => {
                self.give_up().await;
                let (relay, stop) = (self.relay.clone().expect("START_VM came first"), self.stop.clone());
                let output = self.output.clone();
                self.begin(async move {
                    let is_off = wake::force(&context, &relay, &output, &stop).await;
                    if is_off { Done::Off(Vec::new()) } else { Done::GivenUp }
                })
            }
            Action::ReleaseVm => {
                self.relay = None;
                self.on = false;
                self.watch = None;
                self.early = None;
                self.ready = None;
                self.prepared = None;
            }
            Action::Record => self.record(output),
            Action::CheckBacklog => {
                let waits = self.listener.has_waiting();
                self.queue.push_back(if waits { EventType::ConnectionWaiting } else { EventType::BacklogEmpty }.into())
            }
            Action::FailWaiting => {
                let why = if output.outcome == Answered::Refused { Refusal::Refused } else { Refusal::Failed };
                let refusing = async {
                    while self.listener.has_waiting() {
                        let Some(incoming) = self.listener.next(Listening::Accept).await else { break };
                        self.refuse(incoming, why, output.retry_after_ms)
                    }
                };
                // More can come for ever, and one that cannot be accepted stays
                // there: a stop and the deadlines have to be seen in between.
                let _ = tokio::time::timeout(REFUSING, refusing).await;
            }
            // Unconfirmed: the connections end all the same, and are reported.
            Action::Exit => {
                self.exit = true;
                if let Some(relay) = self.relay.take() {
                    relay.cancel().await;
                }
            }
        }
    }
    /// The service is told to stop, or has ended: the same steps, since what is
    /// off already is confirmed at once.
    fn turn_off(&mut self) {
        let (context, prepared, relay) = (
            self.context.clone(),
            self.prepared.clone().expect("prepared"),
            self.relay.clone().expect("START_VM came first"),
        );
        // Nobody listens in a service that was never on.
        let ask = std::mem::take(&mut self.on) && self.ready.is_none() && self.outcome.exit_code.is_none();
        let (output, stop) = (self.output.clone(), self.stop.clone());
        self.begin(async move {
            wake::stop(&context, &prepared, &relay, &output, ask, &stop).await.map_or(Done::GivenUp, Done::Off)
        })
    }
    fn take(&mut self, happened: Happened) {
        let event = match happened {
            Happened::Step(step, _) if step != self.step => return,
            Happened::Step(_, done) => match done {
                Done::Locked(Ok(lock)) => {
                    self.lock = Some(lock);
                    let mut event = Event::from(EventType::Locked);
                    event.failures = self.history.0;
                    event.failure_age_ms = self.history.1.map_or(0, |at| clock::wall_ms().saturating_sub(at));
                    event
                }
                Done::Prepared(Ok(Ready::Refused { idle_ms, refusal })) => {
                    self.refused = Some(refusal);
                    Event { idle_ms, ..EventType::Prepared.into() }
                }
                Done::Prepared(Ok(Ready::Prepared(prepared))) => {
                    let idle_ms = prepared.spec.idle_ms;
                    self.prepared = Some(prepared);
                    Event { idle_ms, ..EventType::Prepared.into() }
                }
                Done::Admitted(Ok(Ok(promise))) => {
                    self.judged_ms = Some(clock::wall_ms());
                    self.promise = Some(promise);
                    EventType::Admitted.into()
                }
                Done::Admitted(Ok(Err(refusal))) => {
                    self.judged_ms = Some(clock::wall_ms());
                    self.outcome.message = Some(admission::sentence(&refusal));
                    self.outcome.refusal = Some(refusal);
                    EventType::Refused.into()
                }
                Done::Started(Ok(watch)) => {
                    self.watch = Some(watch);
                    self.on = true;
                    self.queue.push_back(EventType::GuestConnected.into());
                    if let Some(end) = self.early.take() {
                        self.take(Happened::Watched(self.run, end));
                    }
                    return;
                }
                Done::GivenUp => {
                    self.given_up = true;
                    return;
                }
                Done::Connected(Ok(())) => return,
                Done::Off(ports) => {
                    if !ports.is_empty() {
                        self.outcome.listening_ports = Some(ports);
                    }
                    EventType::VmOff.into()
                }
                Done::Locked(Err(failure)) | Done::Prepared(Err(failure)) | Done::Admitted(Err(failure)) => {
                    self.outcome.message = Some(failure.message);
                    EventType::StepFailed.into()
                }
                // No VM_OFF before the engine confirms that nothing runs.
                Done::Started(Err(failure)) => {
                    self.outcome.message = Some(failure.message);
                    self.turn_off();
                    return;
                }
                Done::Connected(Err(failure)) => {
                    self.outcome.message = Some(failure.message);
                    EventType::GuestFailed.into()
                }
            },
            // The machine counts these in every state, also of an earlier run.
            Happened::Relay(_, relay::Event::Closed) => EventType::ConnectionClosed.into(),
            Happened::Relay(_, relay::Event::TargetWaitBegin) => EventType::TargetWaitBegin.into(),
            Happened::Relay(_, relay::Event::TargetWaitEnd) => EventType::TargetWaitEnd.into(),
            Happened::Relay(run, _) if run != self.run => return,
            Happened::Relay(_, relay::Event::Ready) => {
                self.ready = Some(clock::wall_ms());
                EventType::GuestReady.into()
            }
            Happened::Relay(_, relay::Event::Broken(reason)) => {
                self.outcome.message.get_or_insert(reason);
                EventType::GuestFailed.into()
            }
            // The end that a stop asked for is part of that stop.
            Happened::Watched(run, _) if run != self.run => return,
            Happened::Watched(_, end) if !self.on => {
                self.early = Some(end);
                return;
            }
            Happened::Watched(_, Watched::Lost(reason)) => {
                self.outcome.message = Some(reason);
                EventType::GuestFailed.into()
            }
            Happened::Watched(_, Watched::Ended(end)) => {
                self.outcome.exit_code = Some(end.code);
                self.outcome.signal = end.signal;
                self.outcome.out_of_memory = end.out_of_memory;
                EventType::GuestExited.into()
            }
        };
        self.queue.push_back(event);
    }
    fn show(&self, state: State) {
        let now = Status {
            state: match state {
                // Loading the helper can take two minutes, and whoever asks must
                // not take that for a service that sleeps.
                State::Locking | State::Preparing | State::Admitting | State::Booting | State::Configured => "starting",
                State::Running | State::Checking => "running",
                State::Stopping => "stopping",
                _ => "",
            },
            token: self.outcome.token.clone(),
            version: self.prepared.as_ref().map(|prepared| prepared.spec.version.clone()),
            ready_since_ms: self.ready,
            relay: self.relay.clone(),
        };
        self.status.send_if_modified(|old| {
            let same = (old.state, old.ready_since_ms, &old.token, &old.version, old.relay.as_ref().map(Arc::as_ptr))
                == (now.state, now.ready_since_ms, &now.token, &now.version, now.relay.as_ref().map(Arc::as_ptr));
            if !same {
                *old = now;
            }
            !same
        });
    }
    fn forward(&mut self, incoming: Incoming) {
        self.queue.push_back(EventType::ConnectionOpened.into());
        self.relay.as_ref().expect("the machine accepts only while the service is ready").forward(incoming);
    }
    fn refuse(&self, incoming: Incoming, why: Refusal, retry_after_ms: u64) {
        let context = self.context.clone();
        // Nothing is prepared when the lock or `prepare` failed. A definition
        // that cannot be read names no protocol, and then the answer is a reset.
        let protocol = || match &self.prepared {
            Some(prepared) => prepared.spec.protocol,
            None => context.service().spec().ok().flatten().map_or(Protocol::Tcp, |spec| spec.protocol),
        };
        match incoming {
            Incoming::Client(client) => {
                self.refusals.spawn(client.refuse(protocol(), why, retry_after_ms));
            }
            Incoming::Service(stream) => {
                self.refusals.spawn(async move {
                    if let Some(asked) = mesh::asked(&context.store, &context.name, stream).await {
                        asked.refuse(why).await;
                    }
                });
            }
        }
    }
    fn record(&mut self, output: &Output) {
        let mut outcome = std::mem::take(&mut self.outcome);
        outcome.token.clone_into(&mut self.outcome.token);
        outcome.result = match output.outcome {
            Answered::Ready => "ready",
            Answered::Refused => "refused",
            Answered::Failed => "failed",
            Answered::None => "none",
        }
        .into();
        outcome.reason = word(output.reason).map(str::to_owned);
        (outcome.time_ms, outcome.judged_ms) = (clock::wall_ms(), self.judged_ms);
        // `None`: the history in the file stays, so it is written again.
        if let Some(failures) = output.failures {
            self.history = (failures, (failures > 0).then_some(outcome.time_ms));
        }
        (outcome.schema_version, outcome.failures, outcome.last_failure_ms) = (1, self.history.0, self.history.1);
        // A full disk must not leave a service that runs without its driver.
        let service = self.context.service();
        let hidden = self.prepared.as_ref().map_or(&[][..], |prepared| &prepared.secrets);
        outcome.message =
            outcome.message.map(|why| switch::without_secrets(service, &switch::hidden_in(&why, hidden)));
        if let Err(failure) = service.write(Record::Outcome, &outcome) {
            eprintln!("hamn: {}", failure.message);
        }
        // The machine records READY before it gives the lifecycle lock back.
        if output.outcome == Answered::Ready
            && let Some(prepared) = &self.prepared
            && let Err(failure) = service.note_answer(&prepared.spec.version)
        {
            eprintln!("hamn: {}", failure.message);
            // The next replacement would go back to the version before this one.
            // The note has the record removed later; that needs no room on a disk.
            // A replacement that goes on now does it itself.
            if service.is_being_replaced().is_ok_and(|is| !is)
                && let Err(failure) = service.forget_replacement()
            {
                eprintln!("hamn: {}", failure.message);
            }
        }
    }
}
/// `lastResult.reason`: the words of `host/service/record.c`, which the TUI
/// compares.
pub fn word(reason: FailureReason) -> Option<&'static str> {
    Some(match reason {
        FailureReason::None => return None,
        FailureReason::Lock => "lock",
        FailureReason::Prepare => "prepare",
        FailureReason::Admission => "admission",
        FailureReason::Backoff => "backoff",
        FailureReason::Vm => "vm",
        FailureReason::Guest => "guest",
        FailureReason::Panic => "panic",
        FailureReason::NotReady => "notReady",
        FailureReason::Exited => "exited",
    })
}

#[cfg(test)]
#[path = "driver_tests.rs"]
mod tests;
