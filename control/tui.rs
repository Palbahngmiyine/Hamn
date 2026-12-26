use crate::preferences::{self, Workspace};
use crate::platform::{CURRENT, Platform};
use crate::terminal_session::{Event as TerminalEvent, Session};
use crate::{
    model::{Request, Result},
    service,
    termination::Termination,
    tui_keys::{self, RowKey},
    tui_state::{self, State},
};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::StreamExt;
use serde_json::Value;
use std::io::Write;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Gives the terminal back, then prints the cleanup failures of queries that
/// the screen has not shown yet (`query_process::hold_reports`). The terminal
/// can be gone, and stderr with it: eprintln would panic then, and so would
/// the panic hook of ratatui.
struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        let _ = crossterm::execute!(std::io::stdout(), crossterm::event::DisableBracketedPaste);
        let mut stderr = std::io::stderr();
        if let Err(error) = ratatui::try_restore() {
            let _ = writeln!(stderr, "hamn: cannot restore the terminal: {error}");
        }
        for message in crate::query_process::release_reports() {
            let _ = writeln!(stderr, "hamn: {message}");
        }
    }
}

/// Shows the cleanup failures that queries held for the screen while it
/// draws, each as a failure of the view: `!` shows it whole.
fn show_held_reports(state: &mut State) {
    for message in crate::query_process::take_reports() {
        state.fail(crate::model::Failure::new("queryCleanup", message));
    }
}

struct Job {
    generation: u64,
    cancel: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
    reload: Option<tokio::task::JoinHandle<Result<crate::environments::Selection>>>,
    sender: mpsc::Sender<(u64, bool, Result<Value>)>,
    mutation: Option<Request>,
}

fn uncertain(request: &Request) -> Value {
    serde_json::json!({"code":"outcomeUnknown", "operation":request.operation(),
        "target":request.target(), "uid":request.uid, "kubeconfig":request.kubeconfig,
        "message":"The operation may have changed the target. Inspect it before retrying; cancellation does not undo changes."})
}

fn mutation_progress<'a>(
    request: &Request,
    state: &'a mut State,
    other: &'a mut State,
) -> &'a mut State {
    let owner = if request.words.first().is_some_and(|w| w == "k8s") {
        Workspace::Kubernetes
    } else {
        Workspace::Containers
    };
    if state.workspace == owner {
        state
    } else {
        other
    }
}

/// What the user still has to know about changes once the screen is gone,
/// as sentences on stderr: a change that failed or was cancelled, and each
/// change whose outcome is unknown, with its target. A completed change,
/// and one still reported as running, add nothing. A quit that cancels a
/// change ends it after the screen closed, so this is where its end shows.
fn write_outcomes(mut output: impl std::io::Write, states: &[&State]) -> std::io::Result<()> {
    for state in states {
        let status = &state.operation_status;
        // An unknown outcome is told below, with its target.
        if !status.is_empty()
            && tui_state::operation_level(status) == crate::tui_failure::Level::Error
            && !status.starts_with("outcomeUnknown:")
        {
            writeln!(output, "hamn: {}", crate::tui_failure::single_line(status))?;
        }
        for outcome in &state.uncertain {
            writeln!(output, "{}", outcome_line(outcome))?;
        }
    }
    Ok(())
}

/// One line for a change whose outcome is unknown (`uncertain`): the
/// operation, its target, why and what to do before a retry. Control
/// characters of the error become spaces, so that they reach no terminal.
fn outcome_line(outcome: &Value) -> String {
    let text = |value: &Value| value.as_str().map(crate::tui_failure::single_line);
    let mut target = Vec::new();
    if outcome["target"]["hostEngine"] == true {
        target.push("Host Docker Engine".to_owned());
    }
    for key in ["profile", "workspace", "context", "namespace", "name", "dockerConfig"] {
        if let Some(value) = text(&outcome["target"][key]) {
            target.push(format!("{key} {value}"));
        }
    }
    for key in ["uid", "kubeconfig"] {
        if let Some(value) = text(&outcome[key]) {
            target.push(format!("{key} {value}"));
        }
    }
    let mut line = format!(
        "hamn: outcomeUnknown: {}",
        text(&outcome["operation"]).unwrap_or_else(|| "change".into())
    );
    if !target.is_empty() {
        line.push_str(&format!(" ({})", target.join(", ")));
    }
    if let Some(reason) = text(&outcome["error"]["message"]) {
        line.push_str(&format!(": {reason}"));
    }
    line.push('.');
    if let Some(advice) = text(&outcome["message"]) {
        line.push_str(&format!(" {advice}"));
    }
    line
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Some(task) = &self.reload {
            task.abort();
        }
        if self.mutation.is_none() {
            if let Some(task) = &self.task {
                task.abort();
            }
        }
        if let Some(request) = &self.mutation {
            ratatui::restore();
            eprintln!("{}", outcome_line(&uncertain(request)));
        }
    }
}

/// What a change has to say besides its end, as lines of the operation log:
/// what became of each service that a start opened first, and warnings. With
/// the first of them that needs attention, or None.
fn completion_notes(value: &Value) -> (String, Option<String>) {
    let text = |value: &Value| crate::tui_failure::single_line(value.as_str().unwrap_or_default());
    let (mut notes, mut problem) = (String::new(), None);
    let targets = value["startedTargets"].as_array().into_iter().flatten().map(|target| {
        let result = text(&target["result"]);
        let reason = target["message"].as_str().map(|_| format!(": {}", text(&target["message"]))).unwrap_or_default();
        (format!("{} {result}{reason}", text(&target["name"])), matches!(result.as_str(), "refused" | "failed"))
    });
    let warnings = value["warnings"].as_array().into_iter().flatten().map(|warning| (text(warning), true));
    for (note, attention) in targets.chain(warnings) {
        notes.push_str(&format!("{note}\n"));
        if attention {
            problem.get_or_insert(format!("{note} (! shows the log)"));
        }
    }
    (notes, problem)
}

/// What the details of a failed `vm apply` of a service say (core/control.h),
/// as lines of the operation log: the step, what became of the service, and
/// the last output of the build or of the service. Empty for other details.
/// `container`: of a service that is one, and has no VM.
fn failure_notes(details: &Value, container: bool) -> String {
    use crate::tui_failure::single_line;
    let Some(stage) = details["stage"].as_str() else {
        return String::new();
    };
    let mut notes = format!("Failed step: {}\n", single_line(stage));
    let mut note = |text: String| {
        notes.push_str(&text);
        notes.push('\n');
    };
    match (details["rolledBack"].as_bool(), details["previousRunning"].as_bool()) {
        (None, _) => note("Nothing was replaced".into()),
        (Some(false), _) => note("The previous version is not known to be back; vm status shows the unfinished replacement".into()),
        (Some(true), Some(false)) => note("The previous version is back, and stopped".into()),
        (Some(true), _) => note("The previous version is back".into()),
    }
    if let Some(port) = details["waitedForPort"].as_u64() {
        let open: Vec<_> = details["listening"].as_array().into_iter().flatten().map(ToString::to_string).collect();
        let place = if container { "the container" } else { "the VM" };
        note(format!("Waited for port {port}; open in {place}: {}", if open.is_empty() { "none".into() } else { single_line(&open.join(", ")) }));
    }
    if let Some(code) = details["exitCode"].as_i64() {
        note(format!("The service ended with exit code {code}"));
    }
    if let Some(signal) = details["exitSignal"].as_i64() {
        note(format!("The service was {}ended by signal {signal}", if container { "perhaps " } else { "" }));
    }
    if details["oom"] == true {
        let what = if container { "A process in the container was ended for lack of memory" } else { "The VM ran out of memory" };
        note(what.into());
    }
    if details["dataDiskNotRolledBack"] == true {
        note(format!("What the new version wrote to the data {} stays", if container { "volume" } else { "disk" }));
    }
    let output: Vec<_> = details["output"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    if !output.is_empty() {
        note("Last output:".into());
        for line in output {
            // One entry is one line, whatever it holds. The indentation of a
            // Dockerfile excerpt is kept.
            note(format!("  {}", tui_state::clean(&line.replace(['\n', '\r'], " "))));
        }
    }
    notes
}

impl Job {
    // Normal completion and shutdown draining must consume the same result.
    fn finish_mutation(&mut self, result: Result<Value>, state: &mut State, other: &mut State) {
        let Some(request) = self.mutation.take() else {
            return;
        };
        let progress = mutation_progress(&request, state, other);
        // A start that failed names the services it opened first as well; its
        // own error is what needs attention then.
        let said = result.as_ref().map_or_else(|error| error.details.as_ref(), Some);
        if let Some((notes, problem)) = said.map(completion_notes) {
            progress.operation_log.push_str(&notes);
            if let Some(problem) = problem.filter(|_| result.is_ok()) {
                progress.warn(problem);
            }
        }
        if let Err(Some(details)) = result.as_ref().map_err(|error| error.details.as_ref()) {
            progress.operation_log.push_str(&failure_notes(details, CURRENT != Platform::MacVm));
        }
        let (status, error) = match result {
            Ok(_) => ("Operation completed".into(), None),
            Err(error) => (format!("{}: {}", error.code, error.message), Some(error)),
        };
        if let Some(error) = error.filter(|e| e.code == "outcomeUnknown") {
            let mut outcome = uncertain(&request);
            outcome["error"] = serde_json::json!(error);
            progress.uncertain.push(outcome);
        }
        progress.operation_log.push_str(&format!("\n{status}\n"));
        progress.operation_status = status;
    }

    fn cancel(&mut self, state: &mut State) {
        if self.mutation.is_some() {
            return;
        }
        self.stop();
        if let Some(request) = self.mutation.take() {
            state.uncertain.push(uncertain(&request));
        }
        state.loading = false;
        state.refreshing = false;
    }
    /// Stops the work of this job, but not a change that it runs.
    fn stop(&mut self) {
        if self.mutation.is_some() {
            return;
        }
        self.cancel.cancel();
        if let Some(task) = self.reload.take() {
            task.abort();
        }
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.generation += 1;
    }
    /// Runs `request`. A read establishes the view: it replaces the read
    /// before it and is shown as loading. A change runs beside the reads of
    /// the view, which keep refreshing it, so that the screen follows the
    /// change (a VM that starts, then runs); its progress is the operation
    /// status, not `State::loading`, which belongs to the reads.
    fn start(&mut self, request: Request, state: &mut State) {
        if self.mutation.is_some() {
            state.warn("A change is already running; ! shows its log");
            return;
        }
        let mutates = request.mutates();
        if mutates {
            self.stop();
        } else {
            self.cancel(state);
        }
        self.mutation = mutates.then(|| request.clone());
        self.cancel = CancellationToken::new();
        self.generation += 1;
        let generation = self.generation;
        let cancel = self.cancel.clone();
        let sender = self.sender.clone();
        if !mutates {
            state.loading = true;
        }
        self.task = Some(tokio::spawn(async move {
            let (events, mut receiver) = mpsc::channel(32);
            let execution = service::execute_stream(&request, &cancel, Some(events));
            tokio::pin!(execution);
            let result = loop {
                tokio::select! {
                    biased;
                    Some(event) = receiver.recv() => {
                        if sender.send((generation, false, Ok(event))).await.is_err() { return; }
                    }
                    result = &mut execution => break result,
                }
            };
            while let Ok(event) = receiver.try_recv() {
                if sender.send((generation, false, Ok(event))).await.is_err() {
                    return;
                }
            }
            let _ = sender
                .send((generation, true, dry_run_answer(&request, result)))
                .await;
        }));
    }
    fn refresh(&mut self, state: &mut State) {
        if state.environment_picker {
            self.start_query(None, state);
        } else if let Some(invocation) = state.native.clone() {
            self.start_query(Some(invocation), state);
        } else {
            self.start(state.view_request().clone(), state);
        }
    }
    // The periodic tick re-reads the displayed view without marking it as
    // loading: the title and actions stay as they are until the result.
    fn refresh_in_background(&mut self, state: &mut State) {
        self.refresh(state);
        state.refreshing = std::mem::take(&mut state.loading);
    }
    fn start_reload(&mut self, invocation: crate::native::Invocation, state: &mut State) {
        self.cancel(state);
        state.invalidate_results();
        state.loading = true;
        self.reload = Some(tokio::spawn(async move {
            crate::environments::reload(&invocation).await
        }));
    }
    fn start_query(&mut self, invocation: Option<crate::native::Invocation>, state: &mut State) {
        let docker_config = state.docker_config.clone();
        let timeout = state.refresh.timeout;
        self.cancel(state);
        self.cancel = CancellationToken::new();
        let generation = self.generation;
        let sender = self.sender.clone();
        let cancel = self.cancel.clone();
        state.loading = true;
        self.task = Some(tokio::spawn(async move {
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                result = tokio::time::timeout(timeout, async { match invocation {
                    Some(invocation) => {
                        if let Some(profile) = &invocation.hamn_profile {
                            let request = Request { words: vec!["vm".into(), "status".into()], profile: Some(profile.clone()), timeout: 30, ..Default::default() };
                            let (result, status) = tokio::join!(crate::native::query(&invocation), crate::platform::call(&request));
                            let result = result.map_err(|error| tui_state::hamn_query_failure(profile, status.as_ref().ok(), error));
                            // A status that failed is shown as that failure: neither the VM nor Docker was observed.
                            let data = status.unwrap_or_else(|error| serde_json::json!({"statusError":error.message}));
                            let _ = sender.send((generation, false, Ok(serde_json::json!({"type":"runtimeStatus", "data":data})))).await;
                            result
                        } else { crate::native::query(&invocation).await }
                    },
                    None => crate::environments::containers(docker_config.as_deref()).await,
                }}) => result.unwrap_or_else(|_| Err(crate::model::Failure::new("queryTimeout", format!("Query exceeded {} seconds; owned CLI helpers stopped", timeout.as_secs())))),
            };
            let _ = sender.send((generation, true, result)).await;
        }));
    }
    fn dispatch(&mut self, request: Result<Request>, state: &mut State) {
        match request {
            Ok(mut request) if request.mutates() => {
                // A typed command can name a service that no list showed.
                if !request.service && request.words[0] == "vm" {
                    request.service = request.profile.as_deref().is_some_and(crate::platform::is_service_profile);
                }
                state.pending = Some(request);
            }
            Ok(request) => {
                // Only there is a profile a Docker environment.
                if CURRENT == Platform::MacVm {
                    let profile = request.profile.clone().filter(|_| request.words[0] == "vm");
                    state.typed_service = profile.filter(|name| crate::platform::is_service_profile(name));
                }
                self.start(request, state)
            }
            Err(error) => state.fail(error),
        }
    }
}

/// The background lookup of the kinds that the Kubernetes state's cluster
/// serves (`cluster_kinds`). Its task sends `(ticket, kinds)` to the
/// select loop; it never holds a keystroke. Aborting the task drops the
/// lookup's future, which kills and reaps its kubectl.
struct KindsLookup {
    task: Option<tokio::task::JoinHandle<()>>,
    sender: mpsc::Sender<(u64, crate::cluster_kinds::Listing)>,
}

impl KindsLookup {
    /// Starts a lookup when the opened prompt of `state` wants one, in place
    /// of the previous one, bounded by the state's query timeout.
    fn start(&mut self, state: &mut State) {
        let target = crate::cluster_kinds::Target::of(&state.request);
        if !state.cluster_kinds.wanted(&target) {
            return;
        }
        self.abort();
        let ticket = state.cluster_kinds.begin(target.clone());
        let deadline = state.refresh.timeout;
        let sender = self.sender.clone();
        self.task = Some(tokio::spawn(async move {
            let kinds = crate::cluster_kinds::lookup(&target, deadline).await;
            let _ = sender.send((ticket, kinds)).await;
        }));
    }
    /// Stops a lookup for a kubeconfig or context that `state` no longer has.
    fn retarget(&mut self, state: &mut State) {
        let target = crate::cluster_kinds::Target::of(&state.request);
        if state.cluster_kinds.retarget(&target) {
            self.abort();
        }
    }
    fn abort(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
    /// Stops the lookup and waits until its kubectl is reaped, so that none
    /// outlives the TUI.
    async fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
            let _ = task.await;
        }
    }
}

/// The state of the Kubernetes workspace, whichever of the two is shown.
fn kubernetes<'a>(state: &'a mut State, other: &'a mut State) -> &'a mut State {
    if state.workspace == Workspace::Kubernetes {
        state
    } else {
        other
    }
}

/// The result of a typed read, as the screen takes it. A dry run of
/// `vm apply` asks what the apply would do, and why it would be refused is
/// that answer: it is shown like one, as text of the detail that stays until
/// Esc, and not as a failed refresh of the list behind it. Made here, where
/// the result still belongs to its request; a dry run that was cancelled or
/// replaced never reaches the screen.
fn dry_run_answer(request: &Request, result: Result<Value>) -> Result<Value> {
    match result {
        Err(error) if request.dry_run => Ok(serde_json::json!({
            "yaml": format!("{}: {}", error.code, error.message)
        })),
        result => result,
    }
}

/// The `:` commands that quit as `q` does, asking first while a change
/// runs: `q` and `exit`, with or without surrounding spaces.
fn is_quit_command(input: &str) -> bool {
    matches!(input.trim(), "q" | "exit")
}

fn resource_action(
    action: &str,
    state: &mut State,
    job: &mut Job,
    cli: &mut Option<Session>,
    area: ratatui::layout::Rect,
) {
    if action.starts_with("related-")
        || (action == "inspect"
            && state
                .native
                .as_ref()
                .is_some_and(|invocation| invocation.resource.as_deref() == Some("projects")))
    {
        if state.stale || state.loading {
            state.warn("Refresh before opening related resources");
            return;
        }
        let result = state
            .selected()
            .ok_or_else(|| crate::model::Failure::new("noSelection", "Select a resource first"))
            .and_then(|row| {
                crate::native_actions::related(state.native.as_ref().unwrap(), &row, action)
            });
        match result {
            Ok(invocation) => {
                job.cancel(state);
                state.invalidate_results();
                state.native = Some(invocation);
                job.refresh(state);
            }
            Err(error) => state.fail(error),
        }
        return;
    }
    row_action(state, job, cli, area, |invocation, row| {
        crate::native_actions::selected(invocation, row, action)
    });
}

/// Runs the action that `build` makes of the selected row of the current
/// list: a change waits for confirmation, anything else opens in the
/// internal terminal. Previous rows are not acted on.
fn row_action(
    state: &mut State,
    job: &mut Job,
    cli: &mut Option<Session>,
    area: ratatui::layout::Rect,
    build: impl FnOnce(&crate::native::Invocation, &Value) -> Result<crate::native_actions::Action>,
) {
    let result = if state.stale || state.loading {
        Err(crate::model::Failure::new(
            "staleData",
            "refresh before acting on previous data",
        ))
    } else {
        state
            .native
            .as_ref()
            .zip(state.selected())
            .ok_or_else(|| crate::model::Failure::new("noSelection", "select a resource first"))
            .and_then(|(invocation, row)| build(invocation, &row))
    };
    match result {
        Ok(action) if action.changes => state.pending_native = Some(action),
        Ok(action) => {
            job.cancel(state);
            if let Some(session) = open_cli(action.invocation, area, state) {
                *cli = Some(session);
            }
        }
        Err(error) => state.fail(error),
    }
}

/// Runs a CLI in the internal terminal. A program that is not installed
/// and a terminal that cannot be opened are reported as different failures.
fn open_cli(
    invocation: crate::native::Invocation,
    area: ratatui::layout::Rect,
    state: &mut State,
) -> Option<Session> {
    let program = invocation.program();
    match Session::start(invocation, area.width, area.height) {
        Ok(session) => Some(session),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            state.fail(crate::model::Failure::new(
                "cliUnavailable",
                format!("{program}: {error}"),
            ));
            None
        }
        Err(error) => {
            state.fail(crate::model::Failure::new(
                "terminalUnavailable",
                format!("Cannot open a terminal for {program}: {error}"),
            ));
            None
        }
    }
}

fn current_target(state: &State) -> Option<preferences::Target> {
    let invocation = state.native.as_ref()?;
    if let Some(name) = &invocation.hamn_profile {
        return Some(preferences::Target::Hamn { name: name.clone() });
    }
    let args = crate::native_actions::connections(&invocation.args, invocation.workspace, None);
    let mut args = args.iter();
    let (mut context, mut namespace, mut config) = (None, None, None);
    while let Some(arg) = args.next() {
        let names: &[&str] = if invocation.workspace == Workspace::Containers {
            &["--context", "-c", "--config"]
        } else {
            &["--context", "--namespace", "-n", "--kubeconfig"]
        };
        let name = names.iter().find(|name| {
            arg == **name
                || arg.starts_with(&format!("{name}="))
                || (name.len() == 2 && arg.starts_with(**name))
        })?;
        let value = if arg == name {
            args.next()?.clone()
        } else {
            arg[name.len()..].trim_start_matches('=').into()
        };
        match *name {
            "--context" | "-c" => context = Some(value),
            "--namespace" | "-n" => namespace = Some(value),
            _ => config = Some(value),
        }
    }
    if invocation.workspace == Workspace::Kubernetes {
        Some(preferences::Target::Kubernetes {
            name: context?,
            namespace,
            config,
        })
    } else {
        Some(preferences::Target::Docker {
            name: context?,
            config,
        })
    }
}
fn apply_target(target: preferences::Target, state: &mut State, other: &mut State) -> Result<()> {
    if CURRENT != Platform::MacVm && matches!(target, preferences::Target::Hamn { .. }) {
        return Err(crate::model::Failure::new("unsupportedOnPlatform", "Hamn profiles require macOS"));
    }
    let workspace = if matches!(target, preferences::Target::Kubernetes { .. }) {
        Workspace::Kubernetes
    } else {
        Workspace::Containers
    };
    if workspace != state.workspace {
        std::mem::swap(state, other);
    }
    state.invalidate_results();
    state.environment_picker = false;
    match target {
        preferences::Target::Hamn { name } => {
            state.request.profile = Some(name);
            state.docker_context = None;
        }
        preferences::Target::Docker { name, config } => {
            state.request.profile = None;
            state.docker_context = Some(name);
            state.docker_config = config;
        }
        preferences::Target::Kubernetes {
            name,
            namespace,
            config,
        } => {
            state.request.context = Some(name);
            state.request.namespace = namespace;
            state.request.kubeconfig = config;
            state.request.all_namespaces = false;
        }
    }
    state.native = Some(crate::native::parse("", state)?);
    Ok(())
}

async fn background_event(sessions: &mut [Session]) -> (usize, std::io::Result<TerminalEvent>) {
    if sessions.is_empty() {
        return std::future::pending().await;
    }
    let pending: Vec<_> = sessions
        .iter_mut()
        .map(|session| Box::pin(session.next()))
        .collect();
    let (result, index, _) = futures_util::future::select_all(pending).await;
    (index, result)
}
fn terminal_output(session: &mut Session, event: TerminalEvent) {
    if let TerminalEvent::Output(bytes) = event {
        session.parser.process(&bytes);
        let replies = std::mem::take(&mut session.parser.callbacks_mut().0);
        if !replies.is_empty() {
            let _ = session.write(&replies);
        }
    }
}
fn draw_sessions(frame: &mut ratatui::Frame, sessions: &[Session], selected: usize, workspace: Workspace) {
    use crate::tui_theme as theme;
    use ratatui::widgets::{Block, List, ListItem, ListState};
    let rows: Vec<_> = sessions
        .iter()
        .map(|session| {
            ListItem::new(tui_state::clean(&format!(
                "#{} {} | {} | {}",
                session.id,
                session.summary(),
                session.invocation.target,
                session
                    .exit
                    .map_or("running".into(), |code| format!("exit {code}"))
            )))
        })
        .collect();
    frame.render_stateful_widget(
        List::new(rows)
            .block(
                Block::bordered()
                    .border_style(theme::border(workspace))
                    .title(ratatui::text::Line::styled(
                        " Sessions: Enter resumes | d terminates owned CLI and helpers | Esc browser ",
                        theme::key(workspace),
                    )),
            )
            .highlight_style(theme::badge(workspace))
            .highlight_symbol("> "),
        frame.area(),
        &mut ListState::default().with_selected((!sessions.is_empty()).then_some(selected)),
    );
}

/// Runs a key of the selected row, as `tui_keys::row_key` decided it.
fn run_row_key(
    key: RowKey,
    state: &mut State,
    job: &mut Job,
    cli: &mut Option<Session>,
    menu: &mut Option<Menu>,
    area: ratatui::layout::Rect,
) {
    match key {
        RowKey::StartVm => {
            state.pending = Some(Request {
                words: vec!["vm".into(), "start".into()],
                profile: state.native.as_ref().and_then(|i| i.hamn_profile.clone()),
                yes: true,
                timeout: 600,
                ..Default::default()
            })
        }
        RowKey::Logs => *menu = Menu::logs(state),
        RowKey::Shell => match Menu::shell(state) {
            Some(containers) => *menu = Some(containers),
            None => row_action(state, job, cli, area, |invocation, row| {
                crate::native_actions::shell(invocation, row, None)
            }),
        },
        RowKey::PortForward => {
            if let Err(error) = state.open_port_forward() {
                state.fail(error);
            }
        }
        RowKey::Native(action) => resource_action(action, state, job, cli, area),
        RowKey::Hamn(action) => {
            let request = state.action(action);
            job.dispatch(request, state);
        }
        RowKey::Detail => match state.enter() {
            Ok(Some(request)) => job.dispatch(Ok(request), state),
            Ok(None) => {}
            Err(error) => state.fail(error),
        },
    }
}

enum MenuAction {
    Native(&'static str),
    Log(Option<String>, bool),
    Shell(String),
    Target(preferences::Target),
}
struct Menu {
    title: String,
    items: Vec<(String, MenuAction)>,
    selected: usize,
}
impl Menu {
    fn actions(state: &State) -> Option<Self> {
        let invocation = state.native.as_ref()?;
        let row = state.selected()?;
        Some(Self {
            title: "Resource actions (Enter selects; Esc cancels)".into(),
            selected: 0,
            items: crate::native_actions::available(invocation, &row)
                .into_iter()
                .map(|name| {
                    let label = if invocation.workspace == Workspace::Containers
                        && invocation.resource.as_deref() == Some("projects")
                        && name == "related-pods"
                    {
                        "Project containers"
                    } else {
                        name
                    };
                    (label.into(), MenuAction::Native(name))
                })
                .collect(),
        })
    }
    fn logs(state: &State) -> Option<Self> {
        let invocation = state.native.as_ref()?;
        let row = state.selected()?;
        let mut items = vec![(
            "Follow latest 200 lines with timestamps (default container)".into(),
            MenuAction::Log(None, false),
        )];
        if invocation.workspace == Workspace::Kubernetes {
            items.push((
                "Previous instance: latest 200 lines with timestamps".into(),
                MenuAction::Log(None, true),
            ));
            for field in ["containers", "initContainers", "ephemeralContainers"] {
                for container in row["spec"][field]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["name"].as_str())
                {
                    items.push((
                        format!("{container}: follow latest 200 lines"),
                        MenuAction::Log(Some(container.into()), false),
                    ));
                    items.push((
                        format!("{container}: previous instance"),
                        MenuAction::Log(Some(container.into()), true),
                    ));
                }
            }
        }
        Some(Self {
            title: "Logs (Enter selects; Esc cancels)".into(),
            items,
            selected: 0,
        })
    }
    /// The containers of a Pod that has several, as k9s asks before a
    /// shell; `None` for one container or none, where kubectl picks it.
    fn shell(state: &State) -> Option<Self> {
        let invocation = state.native.as_ref()?;
        if invocation.workspace != Workspace::Kubernetes {
            return None;
        }
        let row = state.selected()?;
        let containers: Vec<String> = row["spec"]["containers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|container| container["name"].as_str().map(String::from))
            .collect();
        (containers.len() > 1).then(|| Self {
            title: "Shell in container (Enter selects; Esc cancels)".into(),
            items: containers
                .into_iter()
                .map(|name| (name.clone(), MenuAction::Shell(name)))
                .collect(),
            selected: 0,
        })
    }
    fn draw(&self, frame: &mut ratatui::Frame, workspace: Workspace) {
        use crate::tui_theme as theme;
        use ratatui::widgets::{Block, List, ListItem, ListState};
        let rows: Vec<_> = self
            .items
            .iter()
            .map(|(name, _)| ListItem::new(tui_state::clean(name)))
            .collect();
        frame.render_stateful_widget(
            List::new(rows)
                .block(
                    Block::bordered()
                        .border_style(theme::border(workspace))
                        .title(ratatui::text::Line::styled(
                            format!(" {} ", self.title),
                            theme::key(workspace),
                        )),
                )
                .highlight_style(theme::badge(workspace))
                .highlight_symbol("> "),
            frame.area(),
            &mut ListState::default().with_selected(Some(self.selected)),
        );
    }
}

/// Hands the terminal back and stops this process until it is continued, as
/// a shell's job control expects after Ctrl-Z, then takes the terminal again.
/// Windows has no job control: the terminal is left as it is there.
fn suspend_for_job_control(terminal: &mut ratatui::DefaultTerminal) {
    #[cfg(unix)]
    {
        ratatui::restore();
        unsafe {
            libc::raise(libc::SIGSTOP);
        }
        *terminal = ratatui::init();
    }
    #[cfg(not(unix))]
    let _ = terminal;
}

/// A Windows console never asks the TUI to suspend.
#[cfg(windows)]
struct NoSuspend;
#[cfg(windows)]
impl NoSuspend {
    async fn recv(&mut self) -> Option<()> {
        std::future::pending().await
    }
}

/// Reject conflicting engine selectors before the workspace split discards
/// any fields. Otherwise the initial CLI query could run on a different host.
fn validate_startup(request: &Request) -> Result<()> {
    if CURRENT != Platform::MacVm {
        if request.context.is_some()
            && request.docker_config.is_some()
            && (request.kubeconfig.is_some() || request.namespace.is_some())
        {
            return Err(crate::model::Failure::new(
                "invalidRequest",
                "use --context with either Docker or Kubernetes options",
            ));
        }
        let mut read = request.clone();
        read.words = vec!["docker".into(), "containers".into(), "list".into()];
        read.validate()?;
    }
    Ok(())
}

/// A Docker and Kubernetes context can share a name. Apply a bare context
/// to the initial workspace unless a configuration flag names its owner.
fn startup_targets(mut request: Request, first: Workspace, platform: Platform) -> (Request, Request) {
    let mut other = request.clone();
    if platform != Platform::MacVm {
        let owner = if request.docker_config.is_some() {
            Workspace::Containers
        } else if request.kubeconfig.is_some() || request.namespace.is_some() {
            Workspace::Kubernetes
        } else {
            first
        };
        if owner == first {
            other.context = None;
        } else {
            request.context = None;
        }
    }
    (request, other)
}

/// The first-run picker has no target until Enter. Its placeholder states
/// never dispatch a query. Later settings changes just swap live states.
fn initial_targets(
    request: Request,
    saved: Option<Workspace>,
    platform: Platform,
) -> (Request, Request, Option<Request>) {
    if saved.is_none() && platform != Platform::MacVm {
        return (Request::default(), Request::default(), Some(request));
    }
    let (initial, alternate) = startup_targets(request, saved.unwrap_or(Workspace::Containers), platform);
    (initial, alternate, None)
}

fn open_workspace(request: Request, workspace: Workspace) -> State {
    let mut state = State::for_workspace(request, workspace);
    if state.request.operation() != "k8s contexts list" {
        state.native = crate::native::parse("", &state).ok();
    }
    state
}

pub async fn run(request: Request) -> std::io::Result<()> {
    validate_startup(&request).map_err(|error| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{}: {}", error.code, error.message))
    })?;
    let preferences_path = preferences::path()?;
    let mut settings_error = String::new();
    let saved = match preferences::load(&preferences_path) {
        Ok(value) => value,
        Err(error) => {
            settings_error = error.to_string();
            None
        }
    };
    let mut choosing = saved.is_none();
    let mut settings = false;
    let mut choice = saved.unwrap_or(Workspace::Containers).index();
    let first = saved.unwrap_or(Workspace::Containers);
    let (initial, alternate, mut pending) = initial_targets(request, saved, CURRENT);
    let (mut state, mut other) = if pending.is_some() {
        let mut other = State::new(alternate);
        other.workspace = Workspace::Kubernetes;
        (State::new(initial), other)
    } else {
        let second = if first == Workspace::Containers { Workspace::Kubernetes } else { Workspace::Containers };
        (open_workspace(initial, first), open_workspace(alternate, second))
    };
    let mut terminal = ratatui::init();
    let _restore = Restore;
    // A line on stderr would land in the middle of the screen from now on.
    crate::query_process::hold_reports();
    crossterm::execute!(std::io::stdout(), crossterm::event::EnableBracketedPaste)?;
    let mut cli: Option<Session> = None;
    let mut menu: Option<Menu> = None;
    let mut sessions: Vec<Session> = Vec::new();
    let mut sessions_open = false;
    let mut session_selected = 0;
    let mut remembered_target: Option<preferences::Target> = None;
    let (sender, mut responses) = mpsc::channel(16);
    let mut job = Job {
        generation: 0,
        cancel: CancellationToken::new(),
        task: None,
        reload: None,
        sender,
        mutation: None,
    };
    let (mutation_sender, mut mutation_responses) = mpsc::channel(64);
    let mut mutation_job = Job {
        generation: 0,
        cancel: CancellationToken::new(),
        task: None,
        reload: None,
        sender: mutation_sender,
        mutation: None,
    };
    let (kinds_sender, mut kinds_results) = mpsc::channel(4);
    let mut kinds = KindsLookup {
        task: None,
        sender: kinds_sender,
    };
    let mut exit_after_cancel = false;
    if !choosing {
        job.refresh(&mut state);
    }
    let mut events = EventStream::new();
    let mut refresh = tokio::time::interval(std::time::Duration::from_millis(250));
    let mut terminate = Termination::new()?;
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    #[cfg(unix)]
    let mut suspend =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(libc::SIGTSTP))?;
    // There is no job control.
    #[cfg(windows)]
    let (mut interrupt, mut suspend) = (tokio::signal::windows::ctrl_c()?, NoSuspend);
    let mut draw_error = None;
    loop {
        // Every change of the Kubernetes context or kubeconfig passes here
        // before the next draw or key: a lookup for the previous one stops.
        kinds.retarget(kubernetes(&mut state, &mut other));
        show_held_reports(&mut state);
        if let Err(error) = terminal.draw(|frame| {
            if let Some(session) = &cli {
                session.draw(frame);
            } else if sessions_open {
                draw_sessions(frame, &sessions, session_selected, state.workspace);
            } else if let Some(menu) = &menu {
                menu.draw(frame, state.workspace);
            } else if choosing {
                tui_state::draw_choice(frame, choice, settings, &settings_error)
            } else {
                tui_state::draw(frame, &state)
            }
        }) {
            draw_error = Some(error);
            break;
        }
        tokio::select! {
            result = async { match job.reload.as_mut() {
                Some(task) => task.await,
                None => std::future::pending().await,
            }} => {
                job.reload.take();
                let result = result.map_err(|e| crate::model::Failure::new("cliError", e))
                    .and_then(|result| result).and_then(|selection| selection.apply(&mut state));
                match result {
                    Ok(()) => job.refresh(&mut state),
                    Err(error) => { state.refresh.complete(false, std::time::Instant::now()); state.accept(Err(error)); },
                }
            },
            (index, event) = background_event(&mut sessions) => {
                match event {
                    Ok(event) => terminal_output(&mut sessions[index], event),
                    Err(error) => { state.fail(crate::model::Failure::new("terminalUnavailable", format!("Session #{}: {error}", sessions[index].id))); sessions.remove(index); session_selected = session_selected.min(sessions.len().saturating_sub(1)); },
                }
            },
            event = async { match cli.as_mut() { Some(session) => session.next().await, None => std::future::pending().await } } => {
                match event {
                    Ok(TerminalEvent::Output(bytes)) => {
                        let session = cli.as_mut().unwrap(); session.parser.process(&bytes);
                        let replies = std::mem::take(&mut session.parser.callbacks_mut().0);
                        if !replies.is_empty() { let _ = session.write(&replies); }
                    },
                    Ok(TerminalEvent::Exited(code)) => {
                        if exit_after_cancel {
                            cli.take();
                            if mutation_job.mutation.is_none() { break; }
                        }
                        let text = format!("CLI exit code {code}; Enter returns to the list");
                        if code == 0 { state.notify(text) } else { state.warn(text) }
                    },
                    Ok(TerminalEvent::Ended | TerminalEvent::InputProgress) => {},
                    Err(error) => { state.fail(crate::model::Failure::new("terminalUnavailable", error)); cli.take(); job.refresh(&mut state); },
                }
            },
            _ = terminate.recv() => {
                if let Some(session) = &mut cli {
                    let completed = session.exit.is_some();
                    let _ = session.signal(libc::SIGTERM);
                    mutation_job.cancel.cancel(); exit_after_cancel = true;
                    if completed { cli.take(); if mutation_job.mutation.is_none() { break; } }
                    continue;
                }
                if mutation_job.mutation.is_none() { break; }
                mutation_job.cancel.cancel(); exit_after_cancel = true;
            },
            _ = interrupt.recv() => {
                if let Some(session) = &mut cli { let _ = session.signal(libc::SIGINT); continue; }
                if mutation_job.mutation.is_none() { break; }
                state.quit_confirmation = true;
            },
            Some((generation, finished, result)) = mutation_responses.recv() => {
                if generation == mutation_job.generation {
                    if finished { state.quit_confirmation = false; }
                    if finished {
                        mutation_job.finish_mutation(result, &mut state, &mut other);
                        if let Some(task) = mutation_job.task.take() { let _ = task.await; }
                        if exit_after_cancel { break; }
                        if job.reload.is_none() { job.refresh(&mut state); }
                    } else if let Ok(event) = result {
                        let Some(request) = mutation_job.mutation.as_ref() else { continue; };
                        let progress = mutation_progress(request, &mut state, &mut other);
                        let text = event["text"].as_str().unwrap_or_default();
                        progress.operation_log.push_str(text);
                        if progress.operation_log.len() > 1024 * 1024 {
                            let mut split = progress.operation_log.len() - 1024 * 1024;
                            while !progress.operation_log.is_char_boundary(split) { split += 1; }
                            progress.operation_log.drain(..split);
                        }
                    }
                }
            },
            _ = suspend.recv() => suspend_for_job_control(&mut terminal),
            Some((generation, finished, result)) = responses.recv() => {
                if generation == job.generation {
                    if finished {
                        if let Some(request) = job.mutation.take() {
                            if result.as_ref().is_err_and(|error| error.code == "outcomeUnknown") {
                                state.uncertain.push(uncertain(&request));
                            }
                        }
                    }
                    let vm_not_ready = result.as_ref().is_err_and(|error| error.code == tui_state::VM_NOT_READY);
                    if finished && state.native.is_some() {
                        state.connection_status = if result.is_ok() { "Available" } else if vm_not_ready { "Waiting for the Hamn VM" } else { "Connection failed" }.into();
                    }
                    if finished && result.is_ok() && !state.environment_picker {
                        if let Some(target) = current_target(&state).filter(|target| Some(target) != remembered_target.as_ref()) {
                            if let Err(error) = preferences::remember_target(&preferences_path, target.clone(), false) { state.operation_status = format!("Recent target was not saved: {error}"); }
                            else { remembered_target = Some(target); }
                        }
                    }
                    if finished && vm_not_ready { state.refresh.wait(std::time::Instant::now()); }
                    else if finished { state.refresh.complete(result.is_ok(), std::time::Instant::now()); }
                    state.accept(result);
                }
            }
            Some((ticket, result)) = kinds_results.recv() => {
                kubernetes(&mut state, &mut other).cluster_kinds.finish(ticket, result);
            }
            _ = refresh.tick() => {
                if state.refresh.due(std::time::Instant::now()) && cli.is_none() && menu.is_none() && !sessions_open && !choosing && state.may_refresh_in_background() {
                    job.refresh_in_background(&mut state);
                }
            }
            event = events.next() => {
                let Some(Ok(event)) = event else { break; };
                if let Event::Key(key) = &event {
                    if key.kind == KeyEventKind::Press && key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::ALT) && matches!(key.code, KeyCode::Char('b' | 's')) {
                        if let Some(session) = cli.take() { sessions.push(session); }
                        sessions_open = key.code == KeyCode::Char('s');
                        session_selected = sessions.len().saturating_sub(1);
                        if !sessions_open { job.refresh(&mut state); }
                        continue;
                    }
                }
                if let Event::Resize(width, height) = event {
                    for session in &mut sessions { if let Err(error) = session.resize(width, height) { state.fail(crate::model::Failure::new("terminalUnavailable", error)); } }
                }
                if sessions_open {
                    if let Event::Key(key) = event {
                        if key.kind == KeyEventKind::Press {
                            match key.code {
                                KeyCode::Esc => { sessions_open = false; job.refresh(&mut state); },
                                KeyCode::Up => session_selected = session_selected.saturating_sub(1),
                                KeyCode::Down => session_selected = (session_selected + 1).min(sessions.len().saturating_sub(1)),
                                KeyCode::Enter if !sessions.is_empty() => { cli = Some(sessions.remove(session_selected)); sessions_open = false; },
                                KeyCode::Char('d') if !sessions.is_empty() => { sessions.remove(session_selected); session_selected = session_selected.min(sessions.len().saturating_sub(1)); },
                                _ => {},
                            }
                        }
                    }
                    continue;
                }
                if let Some(session) = &mut cli {
                    match event {
                        Event::Resize(width, height) => { if let Err(error) = session.resize(width, height) { state.fail(crate::model::Failure::new("terminalUnavailable", error)); } },
                        Event::Paste(text) if session.exit.is_none() => {
                            let bytes = if session.parser.screen().bracketed_paste() { format!("\x1b[200~{text}\x1b[201~").into_bytes() } else { text.into_bytes() };
                            let _ = session.input(&bytes);
                        },
                        Event::Key(key) if key.kind == KeyEventKind::Press => {
                            if session.exit.is_none() && key.code == KeyCode::Char('c') &&
                                key.modifiers == (KeyModifiers::CONTROL | KeyModifiers::ALT) {
                                let _ = session.interrupt_input(); continue;
                            }
                            if session.scroll_key(key) { continue; }
                            if session.exit.is_some() && matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
                                let completed = cli.take().unwrap();
                                if completed.invocation.reset_selection {
                                    job.start_reload(completed.invocation.clone(), &mut state);
                                } else { job.refresh(&mut state); }
                            } else if session.exit.is_none() {
                                let bytes = crate::terminal_io::key_bytes(key, session.parser.screen().application_cursor());
                                let _ = session.input(&bytes);
                            }
                        },
                        _ => {},
                    }
                    continue;
                }
                if exit_after_cancel { continue; }
                if let Event::Paste(text) = &event {
                    state.edit_input(text, false);
                    continue;
                }
                let Event::Key(key) = event else { continue; };
                if key.kind != KeyEventKind::Press { continue; }
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    if mutation_job.mutation.is_none() { break; }
                    state.quit_confirmation = true; continue;
                }
                if let Some(open) = menu.as_mut() {
                    match key.code {
                        KeyCode::Esc => menu = None,
                        KeyCode::Up => open.selected = open.selected.saturating_sub(1),
                        KeyCode::Down => open.selected = (open.selected + 1).min(open.items.len().saturating_sub(1)),
                        KeyCode::Enter => {
                            let mut chosen = menu.take().unwrap();
                            if chosen.items.is_empty() { continue; }
                            match chosen.items.remove(chosen.selected).1 {
                                MenuAction::Target(target) => {
                                    job.cancel(&mut state);
                                    match apply_target(target, &mut state, &mut other) { Ok(()) => job.refresh(&mut state), Err(error) => state.fail(error) }
                                },
                                MenuAction::Native(action) => {
                                    let key = match action { "logs" => RowKey::Logs, "shell" => RowKey::Shell, "port-forward" => RowKey::PortForward, action => RowKey::Native(action) };
                                    run_row_key(key, &mut state, &mut job, &mut cli, &mut menu, terminal.get_frame().area());
                                },
                                MenuAction::Shell(container) => row_action(&mut state, &mut job, &mut cli, terminal.get_frame().area(), |invocation, row| crate::native_actions::shell(invocation, row, Some(&container))),
                                MenuAction::Log(container, previous) => {
                                    let result = state.selected().ok_or_else(|| crate::model::Failure::new("noSelection", "Selected resource is no longer available"))
                                        .and_then(|row| crate::native_actions::logs(state.native.as_ref().unwrap(), &row, container.as_deref(), previous));
                                    match result {
                                        Ok(action) if !state.stale && !state.loading => {
                                            job.cancel(&mut state); let area = terminal.get_frame().area();
                                            if let Some(session) = open_cli(action.invocation, area, &mut state) { cli = Some(session) }
                                        },
                                        Ok(_) => state.warn("Refresh before reading previous data"),
                                        Err(error) => state.fail(error),
                                    }
                                },
                            }
                        },
                        _ => {},
                    }
                    continue;
                }
                if state.quit_confirmation {
                    match key.code {
                        KeyCode::Char('y') => { mutation_job.cancel.cancel(); exit_after_cancel = true;
                            state.quit_confirmation = false; state.operation_status = "Cancelling; waiting for recovery and cleanup".into(); },
                        KeyCode::Esc | KeyCode::Char('n') => state.quit_confirmation = false,
                        _ => {}
                    }
                    continue;
                }
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('z') {
                    suspend_for_job_control(&mut terminal);
                    continue;
                }
                if choosing {
                    match key.code {
                        KeyCode::Up | KeyCode::Down | KeyCode::Tab => choice = 1 - choice,
                        KeyCode::Char('1') => choice = 0,
                        KeyCode::Char('2') => choice = 1,
                        KeyCode::Enter => {
                            let workspace = if choice == 0 { Workspace::Containers } else { Workspace::Kubernetes };
                            match preferences::save(&preferences_path, workspace) {
                                Err(error) if !(cfg!(not(unix)) && error.kind() == std::io::ErrorKind::Unsupported) => settings_error = error.to_string(),
                                // Without stored preferences (not Unix) the choice holds for this run only.
                                result => {
                                    choosing = false; settings = false;
                                    settings_error = result.err().map(|error| error.to_string()).unwrap_or_default();
                                    if state.workspace != workspace { std::mem::swap(&mut state, &mut other); }
                                    if let Some(request) = pending.take() {
                                        let (initial, alternate) = startup_targets(request, workspace, CURRENT);
                                        state = open_workspace(initial, workspace);
                                        other = open_workspace(alternate, other.workspace);
                                    }
                                    job.refresh(&mut state);
                                },
                            }
                        },
                        KeyCode::Esc if settings => { choosing = false; settings = false; },
                        KeyCode::Char('q') => {
                            if mutation_job.mutation.is_none() { break; }
                            choosing = false; state.quit_confirmation = true;
                        },
                        _ => {},
                    }
                    continue;
                }
                if let Some(action) = &state.pending_native {
                    let area = terminal.get_frame().area();
                    match key.code {
                        KeyCode::Char('y') if tui_state::native_confirmation_visible(action, area) => {
                            let action = state.pending_native.take().unwrap(); job.cancel(&mut state);
                            if let Some(session) = open_cli(action.invocation, area, &mut state) { cli = Some(session) }
                        },
                        KeyCode::Esc | KeyCode::Char('n') => state.pending_native = None,
                        _ => {},
                    }
                    continue;
                }
                if state.pending.is_some() {
                    match key.code {
                        KeyCode::Char('y') if tui_state::confirmation_visible(state.pending.as_ref().unwrap(), terminal.get_frame().area()) => {
                            let request = state.pending.take().unwrap();
                            if let Err(error) = tui_state::still_confirmed(&request, CURRENT, crate::platform::is_service_profile) {
                                state.fail(error);
                            } else if mutation_job.mutation.is_none() {
                                state.operation_log.clear();
                                state.operation_status = format!("{} in progress; ! shows logs", request.operation());
                                mutation_job.start(request, &mut state);
                            } else { state.warn("A change is already running"); }
                        },
                        KeyCode::Esc | KeyCode::Char('n') => state.pending = None,
                        _ => {}
                    }
                    continue;
                }
                if state.input.is_some() {
                    match key.code {
                        KeyCode::Esc => state.close_input(),
                        KeyCode::Backspace => state.edit_input("", true),
                        KeyCode::Up => state.recall_command(true),
                        KeyCode::Down => state.recall_command(false),
                        // The cursor stays at the end of the input, so → has
                        // nothing to move over; while typing, Tab completes
                        // instead of switching the workspace.
                        KeyCode::Tab | KeyCode::Right => state.complete_input(),
                        KeyCode::Char(c) => state.edit_input(&c.to_string(), false),
                        KeyCode::Enter => {
                            let (prefix, input) = state.input.take().unwrap();
                            if let Some((invocation, row)) = state.forward.take() {
                                assert_eq!(prefix, tui_state::PORT_FORWARD, "a port-forward waits only at its prompt");
                                match crate::native_actions::port_forward(&invocation, &row, &input) {
                                    Ok(action) => {
                                        job.cancel(&mut state);
                                        let area = terminal.get_frame().area();
                                        if let Some(session) = open_cli(action.invocation, area, &mut state) { cli = Some(session) }
                                    },
                                    // The prompt stays with the typed ports, to correct them.
                                    Err(error) => { state.input = Some((prefix, input)); state.forward = Some((invocation, row)); state.fail(error); },
                                }
                            } else if prefix == ':' {
                                state.remember_command(&input);
                                if is_quit_command(&input) {
                                    if mutation_job.mutation.is_none() { break; }
                                    state.quit_confirmation = true; continue;
                                }
                                if let Some(seconds) = input.strip_prefix("refresh-timeout ") {
                                    match seconds.parse::<u64>() {
                                        Ok(seconds @ 1..=300) => state.refresh.timeout = std::time::Duration::from_secs(seconds),
                                        _ => state.warn("refresh-timeout requires 1..300 seconds"),
                                    }
                                    continue;
                                }
                                let context_alias = ["contexts", "ctx"].contains(&input.as_str()) &&
                                    !crate::native::installed_kubectl_plugin(&[input.clone()], Some(0));
                                let legacy = input == "vm" || input.starts_with("vm ") || input.starts_with("k8s ") || input.starts_with("docker containers ") || context_alias;
                                let target = crate::native::command_workspace(&input, state.workspace);
                                if state.workspace != target { job.cancel(&mut state); std::mem::swap(&mut state, &mut other); }
                                if legacy {
                                    let request = state.view(&input);
                                    if request.as_ref().is_ok_and(|r| !r.mutates() && state.access.is_none()) { state.discard_picker(); }
                                    job.dispatch(request, &mut state);
                                } else {
                                    match crate::native::parse(&input, &state) {
                                        Ok(invocation) if invocation.resource.is_some() => {
                                            state.invalidate_results();
                                            state.native = Some(invocation); state.environment_picker = false;
                                            state.selected = Some(0); state.filter.clear(); state.detail = None; state.data = Value::Null;
                                            job.refresh(&mut state);
                                        },
                                        Ok(invocation) => {
                                            job.cancel(&mut state);
                                            let area = terminal.get_frame().area();
                                            if let Some(session) = open_cli(invocation, area, &mut state) { cli = Some(session) }
                                        },
                                        Err(error) => state.fail(error),
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') => {
                        if mutation_job.mutation.is_none() { break; }
                        state.quit_confirmation = true;
                    },
                    KeyCode::Tab => {
                        job.cancel(&mut state); std::mem::swap(&mut state, &mut other);
                        job.refresh(&mut state);
                    },
                    KeyCode::Char('b') | KeyCode::Char('B') => {
                        let favorites = key.code == KeyCode::Char('B');
                        match preferences::targets(&preferences_path, favorites) {
                            Ok(targets) => menu = Some(Menu { title: if favorites { "Favorite targets" } else { "Recent targets" }.into(), selected: 0, items: targets.into_iter().map(|target| (target.label(), MenuAction::Target(target))).collect() }),
                            Err(error) => state.fail(crate::model::Failure::new("preferencesUnavailable", error)),
                        }
                    },
                    KeyCode::Char('f') => if let Some(target) = current_target(&state) {
                        match preferences::remember_target(&preferences_path, target, true) { Ok(()) => state.notify("Favorite toggled; B lists favorites"), Err(error) => state.fail(crate::model::Failure::new("preferencesUnavailable", error)) }
                    },
                    KeyCode::Char('p') => state.refresh.paused = !state.refresh.paused,
                    KeyCode::Char('R') => job.refresh(&mut state),
                    KeyCode::Char('[') | KeyCode::Char(']') => {
                        let seconds = state.refresh.interval.as_secs();
                        state.refresh.interval = std::time::Duration::from_secs(if key.code == KeyCode::Char('[') { (seconds / 2).max(1) } else { (seconds * 2).min(60) });
                        state.refresh.next = std::time::Instant::now() + state.refresh.interval;
                    },
                    KeyCode::Char(',') => { choosing = true; settings = true; choice = state.workspace.index(); },
                    #[cfg(target_os = "macos")]
                    KeyCode::Char('A') if state.workspace == Workspace::Containers && !state.environment_picker => {
                        let request = state.view("vm access"); job.dispatch(request, &mut state);
                    },
                    KeyCode::Char('a') if state.workspace == Workspace::Containers && !state.environment_picker => {
                        if let Some(invocation) = state.native.as_mut().filter(|i| i.resource.as_deref() == Some("containers")) {
                            crate::native::toggle_all(invocation); state.selected = Some(0); job.refresh(&mut state);
                        }
                    },
                    KeyCode::Char('c') if state.vm_panel() && crate::platform::offers_services() => state.edit_settings(),
                    // A mutation: dispatch asks for confirmation with its impact.
                    KeyCode::Char('x') if state.vm_panel() && crate::platform::offers_services() => {
                        let request = state.action("reset"); job.dispatch(request, &mut state);
                    },
                    KeyCode::Char('X') if state.vm_panel() && crate::platform::offers_services() => {
                        let request = state.purge(); job.dispatch(request, &mut state);
                    },
                    KeyCode::Char('v') if !state.environment_picker && state.offers_vm_panel() => {
                        state.save_browser(); state.native = None; state.environment_picker = false;
                        let request = state.view("vm"); job.dispatch(request, &mut state);
                    },
                    KeyCode::Char('e') if state.workspace == Workspace::Containers => {
                        state.open_picker(); state.environment_picker = true;
                        job.refresh(&mut state);
                    },
                    KeyCode::Char('e') if state.workspace == Workspace::Kubernetes => {
                        state.open_picker();
                        let request = state.view("contexts"); job.dispatch(request, &mut state);
                    },
                    KeyCode::Char('n') if state.workspace == Workspace::Kubernetes => {
                        state.open_picker();
                        let request = state.view("ns"); job.dispatch(request, &mut state);
                    },
                    KeyCode::Char(':') => {
                        state.history_index = None; state.input = Some((':', String::new()));
                        // Lazily, once per cluster: `get` then completes its kinds too.
                        if state.workspace == Workspace::Kubernetes { kinds.start(&mut state); }
                    },
                    KeyCode::Char('/') => state.input = Some(('/', String::new())),
                    KeyCode::Esc if state.help => { state.help = false; state.scroll = 0; },
                    KeyCode::Esc if state.access.is_some() && (state.detail.is_some() || state.show_operation) => {
                        if state.show_operation { state.show_operation = false; } else { state.detail = None; }
                        state.scroll = 0;
                    },
                    KeyCode::Esc if state.access.is_some() && !state.filter.is_empty() => state.clear_filter(),
                    KeyCode::Esc => {
                        state.show_operation = false; state.detail = None; job.cancel(&mut state);
                        if state.cancel_picker() { job.refresh(&mut state); }
                        else if state.native.is_none() && (state.request.operation() == "vm list" || state.environment_picker) {
                            state.return_to_browser(); job.refresh(&mut state);
                        } else { state.clear_filter(); }
                    },
                    KeyCode::Down | KeyCode::Char('j') => state.move_by(1),
                    KeyCode::Up | KeyCode::Char('k') => state.move_by(-1),
                    KeyCode::Enter if state.environment_picker => {
                        if let Some(row) = state.selected().filter(|r| r["disabled"] != true) {
                            if row["platform"] == Platform::Wsl.name() {
                                let request = state.open_distribution(&row);
                                job.dispatch(request, &mut state);
                                continue;
                            }
                            if row["environmentKind"] == "docker" {
                                state.docker_context = row["name"].as_str().map(String::from);
                                state.request.profile = None;
                            } else {
                                state.docker_context = None;
                                state.request.profile = row["name"].as_str().map(String::from);
                            }
                            state.environment_picker = false; state.invalidate_results();
                            state.native = crate::native::parse("ps", &state).ok(); job.refresh(&mut state);
                        }
                    },
                    KeyCode::Enter if state.native.is_some() => resource_action("inspect", &mut state, &mut job, &mut cli, terminal.get_frame().area()),
                    KeyCode::Enter => match state.enter() {
                        Ok(Some(request)) if request.operation() == "k8s pods list" => {
                            state.native = crate::native::parse("", &state).ok(); job.refresh(&mut state);
                        },
                        Ok(Some(request)) => job.dispatch(Ok(request), &mut state),
                        Err(error) => state.fail(error),
                        _ => {}
                    },
                    KeyCode::Char('!') => { state.show_operation = !state.show_operation; state.help = false; },
                    KeyCode::Char('m') => { menu = Menu::actions(&state); if menu.is_none() { state.warn("Select a resource to see available actions"); } },
                    KeyCode::Char('?') => { state.help = !state.help; state.scroll = 0; },
                    code => if let Some(row_key) = tui_keys::row_key(&state, code, key.modifiers) {
                        run_row_key(row_key, &mut state, &mut job, &mut cli, &mut menu, terminal.get_frame().area());
                    },
                }
            }
        }
    }
    cli.take();
    sessions.clear();
    job.cancel(&mut state);
    kinds.stop().await;
    if mutation_job.mutation.is_some() {
        mutation_job.cancel.cancel();
        // Keep draining progress so the worker can finish rollback before exit.
        while let Some((_, finished, result)) = mutation_responses.recv().await {
            if finished {
                mutation_job.finish_mutation(result, &mut state, &mut other);
                break;
            }
        }
    }
    if let Some(task) = mutation_job.task.take() {
        let _ = task.await;
    }
    drop(_restore);
    // When the terminal is gone, so is stderr, and ratatui panics while it
    // tells that the cursor could not be shown.
    if terminal.show_cursor().is_err() {
        std::mem::forget(terminal);
    }
    write_outcomes(std::io::stderr().lock(), &[&state, &other])?;
    match draw_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_run_waits_for_the_workspace_before_binding_a_bare_context() {
        use Workspace::*;
        for os in [Platform::LinuxHost, Platform::Wsl] {
            let request = Request { context: Some("work".into()), ..Request::default() };
            let (primary, alternate, pending) = initial_targets(request, None, os);
            assert!(primary.context.is_none() && alternate.context.is_none());
            for chosen in [Containers, Kubernetes] {
                let (initial, other) = startup_targets(pending.clone().unwrap(), chosen, os);
                assert_eq!(initial.context.as_deref(), Some("work"));
                assert!(other.context.is_none());
            }
        }
    }

    #[test]
    fn startup_never_copies_a_context_between_engines_and_clusters() {
        use Workspace::*;
        for os in [Platform::Wsl, Platform::LinuxHost] {
            for first in [Containers, Kubernetes] {
                for owner in [None, Some(Containers), Some(Kubernetes)] {
                    let request = Request {
                        context: Some("work".into()),
                        docker_config: (owner == Some(Containers)).then(|| "docker".into()),
                        kubeconfig: (owner == Some(Kubernetes)).then(|| "kube".into()),
                        ..Request::default()
                    };
                    let (initial, other) = startup_targets(request, first, os);
                    let selected = owner.unwrap_or(first) == first;
                    assert_eq!(initial.context.as_deref(), selected.then_some("work"));
                    assert_eq!(other.context.as_deref(), (!selected).then_some("work"));
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    mod platform {
        use super::*;
        use clap::Parser;

        #[test]
        fn startup_checks_the_target_before_opening_the_terminal() {
            for args in [
                vec!["hamn", "--profile", "Debian"],
                vec!["hamn", "--host-engine", "--context", "work"],
                vec!["hamn", "--context", "work", "--docker-config", "dir", "--kubeconfig", "file"],
            ] {
                let request = Request::try_parse_from(args).unwrap();
                assert_eq!(validate_startup(&request).unwrap_err().code, "invalidRequest");
            }
            let request = Request::try_parse_from(["hamn", "--context", "work", "--docker-config", "config"]).unwrap();
            validate_startup(&request).unwrap();
            let mut containers = State::for_workspace(request, Workspace::Containers);
            let cli = crate::native::parse("ps", &containers).unwrap();
            assert_eq!(cli.args, ["--config", "config", "--context", "work", "ps"]);
            assert_eq!(containers.view("containers").unwrap().context.as_deref(), Some("work"));
            let request = Request::try_parse_from(["hamn", "--host-engine", "--kubeconfig", "missing"]).unwrap();
            validate_startup(&request).unwrap();
            let mut host = State::for_workspace(request.clone(), Workspace::Containers);
            assert!(!host.view("vm").unwrap().host_engine);
            let kube = State::for_workspace(request, Workspace::Kubernetes);
            assert!(!kube.request.host_engine && kube.request.docker_config.is_none());
        }
    }

    #[test]
    fn remembered_target_uses_displayed_context_and_rejects_unstored_connection_overrides() {
        let mut state = State::new(Default::default());
        state.workspace = Workspace::Kubernetes;
        state.request.context = Some("ui-default".into());
        state.native = Some(
            crate::native::parse(
                "get pods --context explicit -n work --kubeconfig /fixture/config",
                &state,
            )
            .unwrap(),
        );
        assert_eq!(
            current_target(&state),
            Some(preferences::Target::Kubernetes {
                name: "explicit".into(),
                namespace: Some("work".into()),
                config: Some("/fixture/config".into())
            })
        );
        state.native = Some(
            crate::native::parse("get pods --context explicit --token secret", &state).unwrap(),
        );
        assert!(current_target(&state).is_none());
        state.workspace = Workspace::Containers;
        state.docker_context = Some("ui-default".into());
        state.native = Some(crate::native::parse("docker --context explicit ps", &state).unwrap());
        assert_eq!(
            current_target(&state),
            Some(preferences::Target::Docker {
                name: "explicit".into(),
                config: None
            })
        );
        state.native =
            Some(crate::native::parse("docker --host unix:///external.sock ps", &state).unwrap());
        assert!(current_target(&state).is_none());
    }
    #[test]
    #[cfg(unix)]
    #[ignore = "requires an isolated PTY and gate from `hamn-dev test tui`"]
    fn resize_and_key_readiness_survive_the_same_poll_batch() {
        use std::{
            io::{Read, Write},
            os::fd::FromRawFd,
            time::Duration,
        };
        struct RawMode;
        impl Drop for RawMode {
            fn drop(&mut self) {
                crossterm::terminal::disable_raw_mode().unwrap();
            }
        }
        crossterm::terminal::enable_raw_mode().unwrap();
        let _raw = RawMode;
        assert!(!crossterm::event::poll(Duration::ZERO).unwrap());
        // Register the resize source before raising its signal synchronously.
        // The parent adds a key and releases a separate pipe gate afterward,
        // so both descriptors are ready before the first event poll.
        assert_eq!(unsafe { libc::raise(libc::SIGWINCH) }, 0);
        println!("SIGNAL_READY");
        std::io::stdout().flush().unwrap();
        let fd: i32 = std::env::var("HAMN_TEST_EVENT_GATE")
            .unwrap()
            .parse()
            .unwrap();
        assert!(fd > 2);
        let mut gate = unsafe { std::fs::File::from_raw_fd(fd) };
        let mut byte = [0];
        gate.read_exact(&mut byte).unwrap();
        assert_eq!(byte, [1]);
        let (mut resized, mut keyed) = (false, false);
        for _ in 0..2 {
            assert!(
                crossterm::event::poll(Duration::from_secs(1)).unwrap(),
                "ready event lost: resize={resized} key={keyed}"
            );
            match crossterm::event::read().unwrap() {
                Event::Resize(100, 24) => resized = true,
                Event::Key(key) if key.code == KeyCode::Char('q') => keyed = true,
                event => panic!("unexpected event: {event:?}"),
            }
        }
        assert!(resized && keyed);
    }
    #[test]
    fn failed_stop_is_reported_in_its_owner_screen_and_exit_output() {
        for hidden in [false, true] {
            for code in ["outcomeUnknown", "operationFailed"] {
                let request = Request {
                    words: vec!["vm".into(), "stop".into()],
                    profile: Some("owned-original".into()),
                    ..Default::default()
                };
                let (sender, _receiver) = mpsc::channel(1);
                let mut job = Job {
                    generation: 3,
                    cancel: CancellationToken::new(),
                    task: None,
                    reload: None,
                    sender,
                    mutation: Some(request),
                };
                let mut state = State::new(Default::default());
                let mut other = State::new(Default::default());
                other.workspace = Workspace::Kubernetes;
                // UI selection can change while the operation runs.
                state.request.profile = Some("new-selection".into());
                if hidden {
                    std::mem::swap(&mut state, &mut other);
                }
                job.finish_mutation(
                    Err(crate::model::Failure::new(
                        code,
                        "stop reconnect diagnostic",
                    )),
                    &mut state,
                    &mut other,
                );
                assert!(job.mutation.is_none());
                let (owner, unrelated) = if hidden {
                    (&other, &state)
                } else {
                    (&state, &other)
                };
                assert!(unrelated.operation_status.is_empty() && unrelated.uncertain.is_empty());
                assert_eq!(
                    owner.operation_status,
                    format!("{code}: stop reconnect diagnostic")
                );
                assert!(owner.operation_log.contains("stop reconnect diagnostic"));
                assert_eq!(owner.uncertain.len(), usize::from(code == "outcomeUnknown"));
                if code == "outcomeUnknown" {
                    assert_eq!(owner.uncertain[0]["operation"], "vm stop");
                    assert_eq!(owner.uncertain[0]["target"]["profile"], "owned-original");
                    assert_eq!(
                        owner.uncertain[0]["error"]["message"],
                        "stop reconnect diagnostic"
                    );
                }
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(180, 40)).unwrap();
                terminal
                    .draw(|frame| tui_state::draw(frame, owner))
                    .unwrap();
                let rendered: String = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(rendered.contains("stop reconnect diagnostic"), "{rendered}");
                let status = owner.operation_status.clone();
                // Both the ordinary receiver and cancellation drain use this
                // consuming method. A duplicate result cannot erase the failure.
                job.finish_mutation(Ok(Value::Null), &mut state, &mut other);
                assert_eq!(
                    if hidden { &other } else { &state }.operation_status,
                    status
                );
                let mut output = Vec::new();
                write_outcomes(&mut output, &[&state, &other]).unwrap();
                let output = String::from_utf8(output).unwrap();
                assert!(
                    output.contains("owned-original") == (code == "outcomeUnknown")
                        && output.contains(code)
                        && output.contains("stop reconnect diagnostic"),
                    "{output}"
                );
                // One sentence per failure: an unknown outcome is told once,
                // with its target, and not again as the status.
                assert_eq!(output.lines().count(), 1, "{output}");
                assert!(
                    output.starts_with("hamn: ") && !output.contains('{'),
                    "{output}"
                );
            }
        }
    }

    #[test]
    fn the_refusal_of_a_dry_run_is_its_answer_and_no_other_failure_is() {
        let refusal = || Err(crate::model::Failure::new("conflict", "disk size cannot shrink"));
        let dry_run = Request {
            words: vec!["vm".into(), "apply".into()],
            dry_run: true,
            ..Default::default()
        };
        let answer = dry_run_answer(&dry_run, refusal()).unwrap();
        assert_eq!(answer["yaml"], "conflict: disk size cannot shrink");
        // The screen shows that text as the detail, which stays until Esc,
        // and counts no failed read.
        let mut state = State::new(Request::default());
        state.accept(Ok(answer));
        assert_eq!(
            state.detail.as_deref(),
            Some("conflict: disk size cannot shrink")
        );
        assert!(state.message.is_empty() && !state.stale);
        // What the dry run reports is passed on as it is.
        let plan = serde_json::json!({"action":"none", "changes":[]});
        assert_eq!(dry_run_answer(&dry_run, Ok(plan.clone())).unwrap(), plan);
        // Every other read keeps its failure: a list that cannot be read is
        // stale, and a VM that is not ready is handled as that.
        for words in [&["vm", "status"][..], &["vm", "list"], &["docker", "containers", "list"]] {
            let read = Request {
                words: words.iter().map(|word| (*word).into()).collect(),
                ..Default::default()
            };
            assert_eq!(dry_run_answer(&read, refusal()).unwrap_err().code, "conflict");
        }
    }

    #[test]
    fn a_start_names_the_targets_that_need_attention() {
        assert_eq!(completion_notes(&serde_json::json!({"state": "running"})), (String::new(), None));
        let (notes, problem) = completion_notes(&serde_json::json!({
            "startedTargets": [{"name": "db", "result": "registered", "message": null},
                {"name": "cache2", "result": "refused", "message": "no memory\n\u{1b}[31mnow"}],
            "warnings": ["/var/lib is a VOLUME"]}));
        assert_eq!(notes, "db registered\ncache2 refused: no memory [31mnow\n/var/lib is a VOLUME\n");
        assert_eq!(problem.as_deref(), Some("cache2 refused: no memory [31mnow (! shows the log)"));
    }

    #[test]
    fn a_failed_start_still_logs_what_became_of_its_targets() {
        let (sender, _receiver) = mpsc::channel(1);
        let mut job = Job {
            generation: 1,
            cancel: CancellationToken::new(),
            task: None,
            reload: None,
            sender,
            mutation: Some(Request { words: vec!["vm".into(), "start".into()], ..Default::default() }),
        };
        let (mut state, mut other) = (State::new(Default::default()), State::new(Default::default()));
        let mut failure = crate::model::Failure::new("operationFailed", "service web did not answer");
        failure.details = Some(serde_json::json!({
            "startedTargets": [{"name": "db", "result": "failed", "message": "no room"}]}));
        job.finish_mutation(Err(failure), &mut state, &mut other);
        assert!(state.operation_log.contains("db failed: no room\n"), "{}", state.operation_log);
        assert_eq!(state.operation_status, "operationFailed: service web did not answer");
        assert!(state.message.is_empty(), "{}", state.message);
    }

    #[test]
    fn a_failed_apply_logs_the_step_the_way_back_and_the_last_output() {
        let notes = |details: Value| failure_notes(&details, false);
        let failed = notes(serde_json::json!({"stage": "start", "rolledBack": true, "previousRunning": true,
            "output": ["listening on 3000", "a\nb \u{1b}]0;title\u{7}"], "waitedForPort": 8080, "listening": [3000, 9000],
            "exitCode": null, "exitSignal": null, "oom": false, "dataDiskNotRolledBack": true}));
        assert_eq!(failed, "Failed step: start\nThe previous version is back\n\
            Waited for port 8080; open in the VM: 3000, 9000\nWhat the new version wrote to the data disk stays\n\
            Last output:\n  listening on 3000\n  a b ]0;title\n");
        let build = notes(serde_json::json!({"stage": "build", "rolledBack": null, "previousRunning": null, "output": []}));
        assert_eq!(build, "Failed step: build\nNothing was replaced\n");
        let ended = notes(serde_json::json!({"stage": "start", "rolledBack": true, "previousRunning": false, "exitCode": 1, "oom": true}));
        assert_eq!(ended, "Failed step: start\nThe previous version is back, and stopped\nThe service ended with exit code 1\nThe VM ran out of memory\n");
        let unknown = notes(serde_json::json!({"stage": "start", "rolledBack": false, "exitSignal": 9, "waitedForPort": 80, "listening": []}));
        assert!(unknown.contains("not known to be back; vm status") && unknown.contains("signal 9") && unknown.contains("open in the VM: none"), "{unknown}");
        let container = failure_notes(&serde_json::json!({"stage": "start", "rolledBack": null, "exitCode": 137, "exitSignal": 9, "oom": true,
            "waitedForPort": 80, "listening": [], "dataDiskNotRolledBack": true}), true);
        assert_eq!(container, "Failed step: start\nNothing was replaced\nWaited for port 80; open in the container: none\n\
            The service ended with exit code 137\nThe service was perhaps ended by signal 9\n\
            A process in the container was ended for lack of memory\n\
            What the new version wrote to the data volume stays\n");
        // The details of another failure have no step.
        assert_eq!(notes(serde_json::json!({"startedTargets": []})), "");
    }

    #[test]
    fn final_outcomes_distinguish_success_known_failure_and_unknown() {
        // What exit prints: nothing for a completed change, a sentence for
        // one that failed, and the target of one whose outcome is unknown.
        // Control characters of a message reach no terminal.
        for (result, expected_code, count, printed) in [
            (Ok(Value::Null), "Operation completed", 0, ""),
            (
                Err(crate::model::Failure::new("cancelled", "before dispatch")),
                "cancelled",
                0,
                "hamn: cancelled: before dispatch\n",
            ),
            (
                Err(crate::model::Failure::new(
                    "outcomeUnknown",
                    "request accepted\nresult \u{1b}[31mlost",
                )),
                "outcomeUnknown",
                1,
                "hamn: outcomeUnknown: k8s pods delete (context owned-cluster, name sample): request accepted result [31mlost. The operation may have changed the target. Inspect it before retrying; cancellation does not undo changes.\n",
            ),
        ] {
            let request = Request {
                words: vec!["k8s".into(), "pods".into(), "delete".into()],
                context: Some("owned-cluster".into()),
                name: Some("sample".into()),
                ..Default::default()
            };
            let (sender, _receiver) = mpsc::channel(1);
            let mut job = Job {
                generation: 1,
                cancel: CancellationToken::new(),
                task: None,
                reload: None,
                sender,
                mutation: Some(request),
            };
            let mut state = State::new(Default::default());
            let mut other = State::new(Default::default());
            other.workspace = Workspace::Kubernetes;
            job.finish_mutation(result, &mut state, &mut other);
            assert!(state.operation_status.is_empty());
            assert!(other.operation_status.contains(expected_code));
            assert_eq!(other.uncertain.len(), count);
            let mut output = Vec::new();
            write_outcomes(&mut output, &[&state, &other]).unwrap();
            assert_eq!(String::from_utf8(output).unwrap(), printed);
        }
        // A change still reported as running, or none at all, adds nothing.
        let mut state = State::new(Default::default());
        let other = State::new(Default::default());
        for status in [
            "",
            "vm start in progress; ! shows logs",
            "Cancelling; waiting for recovery and cleanup",
        ] {
            state.operation_status = status.into();
            let mut output = Vec::new();
            write_outcomes(&mut output, &[&state, &other]).unwrap();
            assert!(output.is_empty(), "{status}");
        }
    }

    #[tokio::test]
    async fn a_change_runs_beside_the_reads_that_refresh_the_view() {
        let (sender, _receiver) = mpsc::channel(1);
        let mut changes = Job {
            generation: 0,
            cancel: CancellationToken::new(),
            task: None,
            reload: None,
            sender,
            mutation: None,
        };
        let mut state = State::new(Request::default());
        state.view("vm").unwrap();
        // A periodic read of the VM panel is running when a start is
        // confirmed. The start is not confirmed for the core (`yes` is
        // unset), and its task is stopped before this test lets it run.
        state.refreshing = true;
        let start = Request {
            words: vec!["vm".into(), "start".into()],
            profile: Some("default".into()),
            ..Default::default()
        };
        assert!(start.mutates());
        changes.start(start, &mut state);
        assert!(changes.mutation.is_some());
        // The read goes on and the view is not shown as loading; once the
        // read has landed, the next one may start while the VM starts.
        assert!(state.refreshing && !state.loading);
        state.refreshing = false;
        assert!(state.may_refresh_in_background());
        changes.task.take().unwrap().abort();
        changes.mutation = None;
        // A read replaces the one before it and is shown as loading.
        state.refreshing = true;
        changes.start(state.request.clone(), &mut state);
        assert!(changes.mutation.is_none());
        assert!(state.loading && !state.refreshing);
        assert!(!state.may_refresh_in_background());
        changes.task.take().unwrap().abort();
    }

    #[test]
    fn q_and_exit_quit_and_nothing_else_does() {
        for quit in ["q", "exit", " exit ", "q "] {
            assert!(is_quit_command(quit), "{quit:?}");
        }
        for other in ["", "ex", "exits", "exit now", "quit", "ps", "Q"] {
            assert!(!is_quit_command(other), "{other:?}");
        }
    }

    #[test]
    fn navigation_cannot_cancel_or_replace_a_mutation() {
        let request = Request {
            words: vec!["vm".into(), "start".into()],
            profile: Some("owned".into()),
            ..Default::default()
        };
        let (sender, _receiver) = mpsc::channel(1);
        let mut job = Job {
            generation: 7,
            cancel: CancellationToken::new(),
            task: None,
            reload: None,
            sender,
            mutation: Some(request),
        };
        let mut state = State::new(Request::default());
        job.cancel(&mut state);
        job.start(Request::default(), &mut state);
        assert!(!job.cancel.is_cancelled());
        assert_eq!(job.generation, 7);
        assert!(state.uncertain.is_empty());
        assert_eq!(
            job.mutation.as_ref().unwrap().profile.as_deref(),
            Some("owned")
        );
        job.mutation = None;
        job.cancel(&mut state);
        assert!(job.cancel.is_cancelled());
    }

    #[test]
    #[ignore = "executed in a PTY by `hamn-dev test tui`; intentionally panics"]
    fn panic_restores_terminal_fixture() {
        let mut terminal = ratatui::init();
        let _restore = Restore;
        terminal
            .draw(|frame| {
                frame.render_widget(
                    ratatui::widgets::Paragraph::new("Hamn panic fixture"),
                    frame.area(),
                )
            })
            .unwrap();
        panic!("intentional terminal restoration fault");
    }
}
