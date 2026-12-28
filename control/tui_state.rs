use crate::model::{Failure, Request, Result};
use crate::platform::{CURRENT, Platform};
use crate::preferences::Workspace;
use crate::tui_failure::Level;
use clap::Parser;
use crate::tui_theme as theme;
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
};
use serde_json::Value;
use crate::model::is_service;
use crate::tui_failure::single_line;

/// The prompt of `State::input` that takes the ports of `State::forward`.
pub const PORT_FORWARD: char = 'F';

// Tokenize shell-style quotes without performing expansions or executing a shell.
// In double quotes, backslash is literal except before $ ` " \ and newline.
pub fn split_command(command: &str) -> Result<Vec<String>> {
    let (mut words, mut word, mut quote, mut escaped, mut started) =
        (Vec::new(), String::new(), None, false, false);
    for c in command.chars() {
        if escaped {
            if c != '\n' {
                if quote == Some('"') && !matches!(c, '$' | '`' | '"' | '\\') {
                    word.push('\\');
                }
                word.push(c);
                started = true;
            }
            escaped = false;
        } else if c == '\\' && quote != Some('\'') {
            escaped = true;
        } else if quote == Some(c) {
            quote = None;
        } else if quote.is_none() && matches!(c, '\'' | '"') {
            quote = Some(c);
            started = true;
        } else if quote.is_none() && matches!(c, ' ' | '\t' | '\n') {
            if started {
                words.push(std::mem::take(&mut word));
                started = false;
            }
        } else {
            word.push(c);
            started = true;
        }
    }
    if escaped || quote.is_some() {
        return Err(Failure::new(
            "invalidRequest",
            "unfinished quote or escape in command",
        ));
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

/// Refresh scheduling uses monotonic time; failures back off to at most 60s.
/// Pausing affects automatic reads only. Manual refresh and navigation still work.
pub struct Refresh {
    pub interval: std::time::Duration,
    pub timeout: std::time::Duration,
    pub paused: bool,
    pub failures: u32,
    pub next: std::time::Instant,
    pub last_success: Option<jiff::Timestamp>,
}
impl Default for Refresh {
    fn default() -> Self {
        Self {
            interval: std::time::Duration::from_secs(2),
            timeout: std::time::Duration::from_secs(30),
            paused: false,
            failures: 0,
            next: std::time::Instant::now(),
            last_success: None,
        }
    }
}
impl Refresh {
    pub fn due(&self, now: std::time::Instant) -> bool {
        !self.paused && now >= self.next
    }
    pub fn complete(&mut self, success: bool, now: std::time::Instant) {
        if success {
            self.failures = 0;
            self.last_success = Some(jiff::Timestamp::now());
        } else {
            self.failures = self.failures.saturating_add(1);
        }
        self.next = now
            + self
                .interval
                .saturating_mul(1u32 << self.failures.min(5))
                .min(std::time::Duration::from_secs(60));
    }
    /// A Hamn VM that is not ready yet is an observed state, not a failed
    /// query. Poll at the normal interval without backoff, so rows appear
    /// soon after the VM starts; last OK still refers to real rows.
    pub fn wait(&mut self, now: std::time::Instant) {
        self.failures = 0;
        self.next = now + self.interval;
    }
    pub fn label(&self) -> String {
        // Whole seconds keep the title width fixed across refreshes.
        let printer = jiff::fmt::temporal::DateTimePrinter::new().precision(Some(0));
        format!(
            "{} {}s | timeout {}s | last OK {}{}",
            if self.paused { "Paused" } else { "Refresh" },
            self.interval.as_secs(),
            self.timeout.as_secs(),
            self.last_success
                .map_or("never".into(), |time| printer.timestamp_to_string(&time)),
            if self.failures > 0 {
                format!(" | retry backoff ({})", self.failures)
            } else {
                String::new()
            }
        )
    }
}

/// The failure code of a Hamn profile Docker query while its VM is not ready.
pub const VM_NOT_READY: &str = "vmNotReady";

/// What the latest start found wrong with a Hamn profile's guest disk, from
/// `guestFilesystem` of `vm status` (core/guest_filesystem.h): Some((damaged,
/// evidence)), or None when that start found nothing wrong or the status does
/// not say. damaged is false for a record that cannot be validated: it is no
/// evidence, and the next start checks the disk again. The evidence already
/// says what failed.
pub(crate) fn guest_disk_problem(status: &Value) -> Option<(bool, String)> {
    let record = status.get("guestFilesystem").filter(|v| v.is_object())?;
    let evidence = record["detail"].as_str().unwrap_or("").to_owned();
    let damaged = matches!(
        record["state"].as_str(),
        Some("errorsRecorded" | "unreadable" | "readOnly")
    );
    Some((damaged, evidence))
}

/// Whether the guest disk of a profile is known to be damaged.
pub(crate) fn guest_disk_damaged(status: &Value) -> bool {
    guest_disk_problem(status).is_some_and(|(damaged, _)| damaged)
}

/// The guest kernel panic that ended the last run of a Hamn profile's VM,
/// from `guestKernelPanic` of `vm status` (core/guest_panic.h), or None when
/// there is none or the status does not say. panicked is false for a record
/// that cannot be validated; detail is then why. at is the UTC time of the
/// panic when the record has one.
pub(crate) struct GuestKernelPanic {
    pub panicked: bool,
    pub detail: String,
    pub at: Option<String>,
}

pub(crate) fn guest_kernel_panic(status: &Value) -> Option<GuestKernelPanic> {
    let record = status.get("guestKernelPanic").filter(|v| v.is_object())?;
    let at = record["observedAt"]
        .as_i64()
        .and_then(|seconds| jiff::Timestamp::from_second(seconds).ok())
        .map(|time| time.to_string());
    Some(GuestKernelPanic {
        panicked: record["state"] == "panicked",
        detail: record["detail"].as_str().unwrap_or("").to_owned(),
        at,
    })
}

/// The header's sentence about a guest kernel panic, and its level.
fn guest_kernel_panic_sentence(panic: &GuestKernelPanic) -> (String, Level) {
    if !panic.panicked {
        return (format!("Guest kernel panic record unreadable: {}", panic.detail), Level::Warning);
    }
    let at = panic.at.as_deref().map(|time| format!(" at {time}")).unwrap_or_default();
    let reason = if panic.detail.is_empty() { "no reason printed" } else { &panic.detail };
    (format!("Guest kernel panicked{at}: {reason}; the report is in logs/serial.log"), Level::Error)
}

/// A Hamn profile's Docker socket answers only once its VM runs and guest
/// Docker is ready. The Docker CLI proves that it could not reach the daemon
/// (`DOCKER_UNREACHABLE`); the VM status observed by the same refresh then
/// explains why and names the key that starts or repairs the VM. Status alone
/// is no proof: recoveryRequired comes from the operation record without a
/// Docker check. Every other failure, such as a usage error, an unknown
/// command or the output limit, keeps its message because starting the VM
/// cannot fix it. Without an observed status (the profile could not be read),
/// or while Docker reports ready, the failure also stays unchanged. A guest
/// disk that a start found damaged comes first: starting cannot repair it.
pub fn hamn_query_failure(profile: &str, status: Option<&Value>, error: Failure) -> Failure {
    let Some(status) = status else {
        return error;
    };
    if is_service(status) {
        return Failure::new(
            VM_NOT_READY,
            format!("{}. v shows the service; e selects another environment.", crate::model::no_docker(profile).message),
        );
    }
    let docker = status["dockerStatus"].as_str().unwrap_or("unavailable");
    if error.code != crate::native::DOCKER_UNREACHABLE || docker == "ready" {
        return error;
    }
    // The message area holds one line, and the header already shows the
    // evidence: say what is wrong and the one action that helps.
    if let Some((true, _)) = guest_disk_problem(status) {
        return Failure::new(
            VM_NOT_READY,
            format!("The guest disk of Hamn VM {profile} is damaged. v, then x resets the disk."),
        );
    }
    let vm = status["state"].as_str().unwrap_or("unknown");
    // vmrun stopped the VM after its kernel panicked; a start runs it again.
    if guest_kernel_panic(status).is_some_and(|panic| panic.panicked) && !matches!(vm, "running" | "starting") {
        return Failure::new(
            VM_NOT_READY,
            format!("Hamn VM {profile} stopped after a guest kernel panic. Press s to start it."),
        );
    }
    let message = match (vm, docker) {
        (_, "recoveryRequired") => {
            format!("Hamn VM {profile} needs recovery. Press s to repair it.")
        }
        ("starting", _) | (_, "preparing") => {
            format!("Hamn VM {profile} is starting; the list appears when Docker is ready.")
        }
        ("running", _) => {
            format!("Docker is unavailable in Hamn VM {profile}. Press s to repair it.")
        }
        _ => format!(
            "Hamn VM {profile} is not running ({vm}). Press s to start it; the list appears when Docker is ready."
        ),
    };
    Failure::new(VM_NOT_READY, message)
}

/// A detail made of one row of the list, which each list that arrives
/// makes again (`State::follow_row_detail`).
#[derive(Clone)]
struct RowDetail {
    /// The identity of the row.
    row: Vec<String>,
    /// The text last made of the row. While `State::detail` holds this
    /// text, the detail is the row's; any other text replaced it.
    shown: String,
}

/// The first line of a row detail whose row the latest list no longer
/// holds; what was read last follows it. Without a colon, it is shown as a
/// sentence and not as a key (`tui_detail`).
const ROW_GONE: &str = "No longer in the list; what follows was read last.";

struct Browser {
    native: Option<crate::native::Invocation>,
    data: Value,
    selected: Option<usize>,
    filter: String,
    scroll: u16,
    request: Request,
    environment_picker: bool,
    detail: Option<String>,
    row_detail: Option<RowDetail>,
    connection_status: String,
    stale: bool,
    show_operation: bool,
}
pub struct State {
    browser: Option<Browser>,
    picker_return: Option<Browser>,
    /// A read-only view over the current Docker target. Its profile and
    /// workspace filter only this query; never inherit them for a command.
    pub access: Option<Request>,
    pub workspace: Workspace,
    pub docker_context: Option<String>,
    pub docker_config: Option<String>,
    pub show_all: bool,
    pub native: Option<crate::native::Invocation>,
    pub environment_picker: bool,
    pub connection_status: String,
    pub runtime: Value,
    pub request: Request,
    /// The profile of the last read that a command or a key asked for, when it is
    /// a service.
    pub typed_service: Option<String>,
    pub data: Value,
    pub selected: Option<usize>,
    pub filter: String,
    /// The prompt line: `:` a command, `/` a filter, or [`PORT_FORWARD`]
    /// the ports of `forward`.
    pub input: Option<(char, String)>,
    /// The list and row whose port-forward waits for its ports. Set exactly
    /// while `input` is the [`PORT_FORWARD`] prompt: the row is kept as it
    /// was chosen, so a refresh meanwhile cannot change the target.
    pub forward: Option<(crate::native::Invocation, Value)>,
    pub history: Vec<String>,
    pub history_index: Option<usize>,
    /// The message under the view. Written only through `notify`, `warn`,
    /// `fail` and `clear_message`, which keep it, its level, its hint and
    /// `message_is_failure` consistent.
    pub message: String,
    pub message_level: Level,
    /// What helps next, shown after the message.
    pub message_hint: Option<&'static str>,
    /// Whether `message` is the summary of `last_error`.
    message_is_failure: bool,
    /// The latest failure, kept whole for the diagnostics view (`!`): the
    /// summary never replaces the raw text. Only the next failure replaces
    /// it, so a later message or a read that succeeds leaves it readable.
    pub last_error: Option<Failure>,
    pub detail: Option<String>,
    /// The row that `detail` is made of, when it is one.
    row_detail: Option<RowDetail>,
    pub pending: Option<Request>,
    pub pending_native: Option<crate::native_actions::Action>,
    /// A read that establishes or replaces the view is running; the title
    /// shows it and actions wait for its rows.
    pub loading: bool,
    /// An automatic refresh re-reads the displayed view. The screen and
    /// actions keep the current rows until its result arrives, so an
    /// unchanged result redraws nothing.
    pub refreshing: bool,
    pub scroll: u16,
    pub stale: bool,
    pub uncertain: Vec<Value>,
    pub quit_confirmation: bool,
    pub refresh: Refresh,
    pub operation_status: String,
    pub operation_log: String,
    pub show_operation: bool,
    /// The help screen covers the view; keys keep their meaning.
    pub help: bool,
    /// What the cluster of this state serves beyond the built-in kinds, for
    /// `:get <kind>` completion. Only the Kubernetes state looks it up.
    pub cluster_kinds: crate::cluster_kinds::ClusterKinds,
}

impl State {
    pub fn new(mut request: Request) -> Self {
        request.words = vec!["docker".into(), "containers".into(), "list".into()];
        if CURRENT == Platform::MacVm {
            request.profile.get_or_insert("default".into());
        } else {
            request.profile = None;
        }
        request.headless = false;
        Self {
            browser: None,
            picker_return: None,
            access: None,
            workspace: Workspace::Containers,
            docker_context: None,
            docker_config: None,
            show_all: false,
            native: None,
            environment_picker: false,
            connection_status: String::new(),
            runtime: Value::Null,
            request,
            data: Value::Null,
            selected: Some(0),
            filter: String::new(),
            input: None,
            forward: None,
            history: Vec::new(),
            history_index: None,
            message: String::new(),
            message_level: Level::Info,
            message_hint: None,
            message_is_failure: false,
            last_error: None,
            detail: None,
            row_detail: None,
            pending: None,
            typed_service: None,
            pending_native: None,
            loading: false,
            refreshing: false,
            scroll: 0,
            stale: false,
            uncertain: Vec::new(),
            quit_confirmation: false,
            refresh: Refresh::default(),
            operation_status: String::new(),
            operation_log: String::new(),
            show_operation: false,
            help: false,
            cluster_kinds: Default::default(),
        }
    }
    pub fn for_workspace(request: Request, workspace: Workspace) -> Self {
        let mut state = Self::new(request);
        state.workspace = workspace;
        if workspace == Workspace::Kubernetes {
            state.request.profile = None;
            if CURRENT != Platform::MacVm {
                state.request.host_engine = false;
                state.request.docker_config = None;
            }
            state.request.words = vec!["k8s".into(), "contexts".into(), "list".into()];
            if let Ok(config) = crate::kubeconfig::load(&state.request) {
                state.request.context = state.request.context.or(config.current_context);
                if let Some(context) = config
                    .contexts
                    .iter()
                    .find(|c| Some(&c.name) == state.request.context.as_ref())
                    .and_then(|c| c.context.as_ref())
                {
                    if config.clusters.iter().any(|entry| {
                        entry.name == context.cluster
                            && entry
                                .cluster
                                .as_ref()
                                .and_then(|c| c.server.as_ref())
                                .is_some_and(|s| !s.is_empty())
                    }) {
                        state.request.namespace =
                            state.request.namespace.or(context.namespace.clone());
                        state.request.words[1] = "pods".into();
                    }
                }
            }
        } else {
            if CURRENT == Platform::MacVm {
                state.request.context = None;
            } else {
                state.docker_context = state.request.context.clone();
                state.docker_config = state.request.docker_config.clone();
                state.request.kubeconfig = None;
            }
            state.request.namespace = None;
        }
        state
    }
    /// Reports a result or a step that the user asked for.
    pub fn notify(&mut self, text: impl Into<String>) {
        self.set_message(Level::Info, text.into(), None);
    }
    /// Says why a key did nothing, or which state blocks it.
    pub fn warn(&mut self, text: impl Into<String>) {
        self.set_message(Level::Warning, text.into(), None);
    }
    /// Shows the summary of a failure. The failure itself stays available
    /// to the diagnostics view until another failure replaces it.
    pub fn fail(&mut self, failure: Failure) {
        let summary = crate::tui_failure::summarize(&failure);
        self.set_message(summary.level, summary.title, summary.hint);
        self.message_is_failure = true;
        self.last_error = Some(failure);
    }
    /// Rows are drawn whose last refresh failed: they may no longer be true.
    pub fn showing_stale_rows(&self) -> bool {
        self.stale && self.data.as_array().is_some_and(|rows| !rows.is_empty())
    }
    pub fn clear_message(&mut self) {
        self.set_message(Level::Info, String::new(), None);
    }
    fn set_message(&mut self, level: Level, text: String, hint: Option<&'static str>) {
        self.message = text;
        self.message_level = level;
        self.message_hint = hint;
        self.message_is_failure = false;
    }
    pub fn hamn_environment(&self) -> bool {
        CURRENT == Platform::MacVm
            && self.workspace == Workspace::Containers
            && self.access.is_none()
            && self.docker_context.is_none()
            && self
                .native
                .as_ref()
                .is_none_or(|command| command.hamn_profile.is_some())
    }
    pub fn offers_vm_panel(&self) -> bool {
        self.hamn_environment() || (CURRENT != Platform::MacVm && self.workspace == Workspace::Containers)
    }
    /// The structured read to refresh, including while a row detail is open.
    pub fn view_request(&self) -> &Request {
        self.access.as_ref().unwrap_or(&self.request)
    }
    pub fn vm_panel(&self) -> bool {
        !self.environment_picker
            && self.native.is_none()
            && (self.offers_vm_panel() || CURRENT == Platform::LinuxHost)
            && self.request.operation() == "vm list"
    }
    /// A distribution is a VM target only. Keep the Docker browser behind
    /// the picker, and follow the selected distribution through the refresh.
    pub fn open_distribution(&mut self, row: &Value) -> Result<Request> {
        let mut distributions = self.data.take();
        if let Some(rows) = distributions.as_array_mut() {
            rows.retain(|row| row["platform"] == Platform::Wsl.name());
        }
        self.cancel_picker();
        self.save_browser();
        let list = self.view("vm")?;
        self.data = distributions;
        self.selected = identity(row).and_then(|key| self.find_identity(&key));
        self.enter()?;
        Ok(list)
    }
    pub fn save_browser(&mut self) {
        if self.native.is_some() {
            let mut browser = self.snapshot();
            // No Docker environment has a profile there: it is the name of the
            // service that was opened last, and nothing would be restored.
            if CURRENT != Platform::MacVm {
                browser.request.profile = None;
            }
            self.browser = Some(browser);
        }
    }
    fn snapshot(&self) -> Browser {
        Browser {
            native: self.native.clone(),
            request: self.request.clone(),
            data: self.data.clone(),
            selected: self.selected,
            filter: self.filter.clone(),
            scroll: self.scroll,
            environment_picker: self.environment_picker,
            detail: self.detail.clone(),
            row_detail: self.row_detail.clone(),
            connection_status: self.connection_status.clone(),
            stale: self.stale,
            show_operation: self.show_operation,
        }
    }
    fn restore(&mut self, browser: Browser) {
        self.native = browser.native;
        self.request = browser.request;
        self.data = browser.data;
        self.selected = browser.selected;
        self.filter = browser.filter;
        self.scroll = browser.scroll;
        self.environment_picker = browser.environment_picker;
        self.detail = browser.detail;
        self.row_detail = browser.row_detail;
        self.connection_status = browser.connection_status;
        self.stale = browser.stale;
        self.show_operation = browser.show_operation;
    }
    pub fn open_picker(&mut self) {
        if self.picker_return.is_none() {
            self.picker_return = Some(self.snapshot());
        }
        self.access = None;
        self.native = None;
        self.environment_picker = false;
        self.detail = None;
        self.show_operation = false;
        self.data = Value::Null;
        self.selected = Some(0);
        self.filter.clear();
        self.scroll = 0;
        self.stale = true;
        self.connection_status = "Connecting".into();
    }
    pub fn discard_picker(&mut self) {
        self.access = None;
        self.picker_return = None;
    }
    pub fn cancel_picker(&mut self) -> bool {
        if let Some(browser) = self.picker_return.take() {
            self.access = None;
            self.restore(browser);
            true
        } else {
            false
        }
    }
    pub fn return_to_browser(&mut self) {
        // No Docker environment has a profile there.
        if CURRENT != Platform::MacVm {
            self.request.profile = None;
        }
        // A service has no containers to return to: the Docker environment
        // stays the one that was shown before the panel. What a typed command
        // reads has no rows that would tell.
        let left = self.request.profile.as_deref();
        if (left.is_some() && left == self.typed_service.as_deref())
            || self.data.as_array().into_iter().flatten().any(|row| is_service(row) && row["name"].as_str() == left)
        {
            self.request.profile = self.browser.as_ref()
                .map_or_else(|| Some("default".into()), |browser| browser.request.profile.clone());
        }
        self.environment_picker = false;
        self.detail = None;
        self.request.words = vec!["docker".into(), "containers".into(), "list".into()];
        if let Some(browser) = self
            .browser
            .take()
            .filter(|b| b.request.profile == self.request.profile)
        {
            self.restore(browser);
        } else {
            self.native = crate::native::parse("", self).ok();
            self.selected = Some(0);
            self.filter.clear();
            self.scroll = 0;
        }
    }
    pub fn invalidate_results(&mut self) {
        self.browser = None;
        self.discard_picker();
        self.data = Value::Null;
        self.stale = true;
        self.selected = Some(0);
        self.filter.clear();
        self.scroll = 0;
        self.detail = None;
        self.pending_native = None;
        if self.forward.take().is_some() {
            self.input = None;
        }
        self.connection_status = "Connecting".into();
    }
    /// `F` on the selected row: the port prompt of its port-forward, which
    /// starts with the first port the row declares.
    pub fn open_port_forward(&mut self) -> Result<()> {
        if self.stale || self.loading {
            return Err(Failure::new(
                "staleData",
                "refresh before acting on previous data",
            ));
        }
        let invocation = self
            .native
            .clone()
            .ok_or_else(|| Failure::new("noSelection", "select a resource list"))?;
        let row = self
            .selected()
            .ok_or_else(|| Failure::new("noSelection", "select a resource first"))?;
        let ports = crate::native_actions::forward_ports(&invocation, &row)?;
        self.forward = Some((invocation, row));
        self.input = Some((PORT_FORWARD, ports));
        Ok(())
    }
    /// Closes the prompt line, and with it a port-forward waiting for ports.
    pub fn close_input(&mut self) {
        self.input = None;
        self.forward = None;
    }
    pub fn rows(&self) -> Vec<&Value> {
        let filter = self.filter.to_lowercase();
        self.data
            .as_array()
            .map(|rows| {
                rows.iter()
                    .filter(|row| {
                        (self.native.is_some()
                            || self.environment_picker
                            || self.workspace != Workspace::Containers
                            || self.show_all
                            || self.view_request().operation() != "docker containers list"
                            || row["State"] == "running")
                            && (filter.is_empty() || label(row).to_lowercase().contains(&filter))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    pub fn selected(&self) -> Option<Value> {
        self.selected
            .and_then(|index| self.rows().get(index).map(|v| (*v).clone()))
    }
    fn find_identity(&self, key: &[String]) -> Option<usize> {
        let rows = self.rows();
        let mut matches = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| identity(row).as_deref() == Some(key));
        let index = matches.next()?.0;
        matches.next().is_none().then_some(index)
    }
    // Filtering preserves the selected identity when it remains uniquely
    // visible. Hiding it must never transfer an action to a different row.
    pub fn edit_input(&mut self, text: &str, backspace: bool) {
        let key = self.selected().and_then(|row| identity(&row));
        if let Some((prefix, input)) = &mut self.input {
            if backspace {
                input.pop();
            } else {
                input.push_str(text);
            }
            if *prefix == '/' {
                self.filter = input.clone();
                self.selected = key.and_then(|key| self.find_identity(&key));
            }
        }
    }
    // Command history stays in memory: arbitrary CLI arguments may contain secrets.
    pub fn remember_command(&mut self, command: &str) {
        self.history_index = None;
        if command.is_empty() || self.history.last().is_some_and(|last| last == command) {
            return;
        }
        if self.history.len() == 100 {
            self.history.remove(0);
        }
        self.history.push(command.into());
    }
    pub fn recall_command(&mut self, previous: bool) {
        if !self
            .input
            .as_ref()
            .is_some_and(|(prefix, _)| *prefix == ':')
            || self.history.is_empty()
        {
            return;
        }
        let index = match self.history_index {
            None if previous => self.history.len() - 1,
            Some(index) if previous => index.saturating_sub(1),
            Some(index) => (index + 1).min(self.history.len()),
            None => return,
        };
        self.history_index = (index < self.history.len()).then_some(index);
        self.input = Some((':', self.history.get(index).cloned().unwrap_or_default()));
    }
    /// What Tab or → appends to the `:` command being typed, shown dimmed
    /// after the cursor; `None` for the filter. See `tui_completion`. The
    /// cluster's kinds are those looked up for this state's kubeconfig and
    /// context, so a lookup for another target is never offered.
    pub fn completion(&self) -> Option<String> {
        match &self.input {
            Some((':', typed)) => crate::tui_completion::suggestion(
                typed,
                self.workspace,
                &self.history,
                self.cluster_kinds
                    .offered(&crate::cluster_kinds::Target::of(&self.request)),
            ),
            _ => None,
        }
    }
    /// What `:get` completes after the last lookup of the cluster's kinds
    /// failed, wholly or partly, and why in one line
    /// (`cluster_kinds::consequence` and `reason`): shown in the border of
    /// the prompt while a Kubernetes command is typed. It never replaces the
    /// message line; `!` shows the whole failure.
    pub fn completion_failure(&self) -> Option<String> {
        match &self.input {
            Some((':', typed))
                if self.workspace == Workspace::Kubernetes
                    && crate::native::command_workspace(typed, self.workspace)
                        == Workspace::Kubernetes =>
            {
                let target = crate::cluster_kinds::Target::of(&self.request);
                let failure = self.cluster_kinds.failure(&target)?;
                Some(format!(
                    "{}: {}",
                    self.cluster_kinds.consequence(&target),
                    crate::cluster_kinds::reason(failure)
                ))
            }
            _ => None,
        }
    }
    /// Takes the completion as if it were typed; without one, nothing changes.
    pub fn complete_input(&mut self) {
        if let Some(rest) = self.completion() {
            self.edit_input(&rest, false);
        }
    }
    pub fn clear_filter(&mut self) {
        let key = self.selected().and_then(|row| identity(&row));
        self.filter.clear();
        self.selected = key.and_then(|key| self.find_identity(&key));
    }
    pub fn move_by(&mut self, delta: isize) {
        if self.detail.is_some() || self.show_operation || self.help {
            self.scroll = self
                .scroll
                .saturating_add_signed(delta.clamp(-32768, 32767) as i16);
            return;
        }
        let count = self.rows().len();
        self.selected = if count == 0 {
            None
        } else {
            Some(match self.selected {
                Some(index) => index.saturating_add_signed(delta).min(count - 1),
                None if delta < 0 => count - 1,
                None => 0,
            })
        };
    }
    pub fn view(&mut self, command: &str) -> Result<Request> {
        let words = match command {
            "vm" => "vm list",
            "containers" => "docker containers list",
            "images" => "docker images list",
            "volumes" => "docker volumes list",
            "networks" => "docker networks list",
            "contexts" | "ctx" => "k8s contexts list",
            "ns" | "namespaces" => "k8s namespaces list",
            "pods" | "po" => "k8s pods list",
            "deployments" | "deploy" => "k8s deployments list",
            "sts" => "k8s statefulsets list",
            "ds" => "k8s daemonsets list",
            "services" | "svc" => "k8s services list",
            "nodes" | "no" => "k8s nodes list",
            "events" => "k8s events list",
            "jobs" => "k8s jobs list",
            "cronjobs" => "k8s cronjobs list",
            "ingresses" => "k8s ingresses list",
            "pvcs" => "k8s pvcs list",
            _ => command,
        };
        let mut request = Request::try_parse_from(
            std::iter::once("hamn".to_owned()).chain(split_command(words)?),
        )
        .map_err(|e| Failure::new("invalidRequest", e))?;
        request.normalize()?;
        crate::platform::admit(&request)?;
        // vm access is itself a list. Rewriting it to vm list would run
        // workspace reclamation on the first refresh.
        if request.operation() == "vm access" {
            request.validate()?;
            self.open_picker();
            self.access = Some(request.clone());
            return Ok(request);
        }
        let context_changed = request
            .context
            .as_ref()
            .is_some_and(|value| Some(value) != self.request.context.as_ref())
            || request
                .kubeconfig
                .as_ref()
                .is_some_and(|value| Some(value) != self.request.kubeconfig.as_ref());
        if request.words.first().is_some_and(|word| word == "docker") {
            // Docker and Kubernetes context names are independent namespaces.
            // Preserve explicit targets; inherit exactly one Docker UI target.
            if request.profile.is_none() && request.context.is_none() && !request.host_engine {
                request.context = self.docker_context.clone();
                if CURRENT == Platform::MacVm && request.context.is_none() {
                    request.profile = self.request.profile.clone();
                }
            }
            if request.context.is_some() {
                request.docker_config =
                    request.docker_config.or_else(|| self.docker_config.clone());
            }
        } else {
            if !request.selects_workspace() {
                request.profile = request.profile.or_else(|| self.request.profile.clone());
            }
            if CURRENT == Platform::MacVm || request.words.first().is_none_or(|word| word != "vm") {
                request.context = request.context.or_else(|| self.request.context.clone());
            }
        }
        if !context_changed {
            request.namespace = request.namespace.or_else(|| self.request.namespace.clone());
        }
        request.kubeconfig = request
            .kubeconfig
            .or_else(|| self.request.kubeconfig.clone());
        if context_changed
            && request.namespace.is_none()
            && request.words.first().is_some_and(|word| word == "k8s")
        {
            let config = crate::kubeconfig::load(&request)?;
            let context = config
                .contexts
                .iter()
                .find(|entry| Some(&entry.name) == request.context.as_ref())
                .and_then(|entry| entry.context.as_ref())
                .ok_or_else(|| {
                    Failure::new("contextNotFound", "selected context is unavailable")
                })?;
            request.namespace = Some(
                context
                    .namespace
                    .clone()
                    .unwrap_or_else(|| "default".into()),
            );
        }
        request.yes = true; // UI confirmation is mandatory before dispatch.
        request.validate()?;
        if !request.mutates() {
            if self.access.is_some() {
                self.discard_picker();
            }
            if request.words.first().is_some_and(|word| word == "docker") {
                // Structured reads establish the displayed Docker environment.
                // Commit its UI target only after validation, so headers, VM
                // controls and subsequent commands cannot refer to another one.
                if self.docker_context != request.context || self.docker_config != request.docker_config {
                    // External engines all have a null profile. Matching only
                    // that profile on Esc would restore the old engine's rows.
                    self.browser = None;
                }
                self.docker_context = request.context.clone();
                self.docker_config = request.docker_config.clone();
            }
            // What `return_to_browser` goes back to, as after `v`.
            if request.words.first().is_some_and(|word| word == "vm") {
                self.save_browser();
            }
            self.native = None;
            self.environment_picker = false;
            self.request = request.clone();
            // Detail commands dispatch once; Esc and periodic refresh must
            // return to the resource list, just like keyboard detail actions.
            if self.request.words.last().is_some_and(|word| word != "list") {
                *self.request.words.last_mut().unwrap() = "list".into();
                self.request.name = None;
                self.request.uid = None;
                self.request.container = None;
                self.request.previous = false;
                self.request.follow = false;
                self.request.watch = false;
                // A dry run of vm apply: the list it returns to takes neither.
                self.request.file = None;
                self.request.dry_run = false;
            }
            self.data = Value::Null;
            self.stale = false;
        }
        self.selected = Some(0);
        self.filter.clear();
        self.detail = None;
        self.scroll = 0;
        Ok(request)
    }
    pub fn action(&self, action: &str) -> Result<Request> {
        if self.access.is_some() {
            return Err(Failure::new("readOnly", "VM access is a read-only view"));
        }
        if self.environment_picker {
            return Err(Failure::new(
                "selectEnvironment",
                "Select an environment with Enter before using resource actions",
            ));
        }
        if self.stale {
            return Err(Failure::new(
                "staleData",
                "refresh this view before acting on previous data",
            ));
        }
        let row = self
            .selected()
            .ok_or_else(|| Failure::new("noSelection", "select a resource first"))?;
        let mut request = self.request.clone();
        *request.words.last_mut().unwrap() = action.into();
        crate::platform::admit(&request)?;
        if request.words[0] == "vm" && row["platform"] == Platform::Wsl.name()
            && !(matches!(action, "start" | "stop") && row["targetable"] == true)
        {
            let why = row["reason"].as_str().unwrap_or("Hamn only starts and stops WSL 2 distributions");
            return Err(crate::platform::unsupported(Platform::Wsl, &request.operation(), why));
        }
        request.yes = true;
        if request.words[0] == "vm" {
            request.profile = row["name"].as_str().map(String::from);
            request.service = is_service(&row);
        } else {
            if CURRENT != Platform::MacVm && request.words[0] == "docker"
                && request.context.is_none() && request.mutates()
            {
                request.host_engine = true;
            }
            request.name = row["Id"]
                .as_str()
                .or_else(|| row["metadata"]["name"].as_str())
                .map(String::from);
            request.uid = row["metadata"]["uid"].as_str().map(String::from);
            if let Some(namespace) = row["metadata"]["namespace"].as_str() {
                request.namespace = Some(namespace.into());
            }
        }
        request.watch = false;
        request.follow = action == "logs" && request.streams_logs();
        request.all_namespaces = false;
        request.validate()?;
        Ok(request)
    }
    /// `X` in the VM panel: `vm delete --purge` of the selected profile.
    pub fn purge(&self) -> Result<Request> {
        let mut request = self.action("delete")?;
        request.purge = true;
        request.validate()?;
        Ok(request)
    }
    /// `c` in the VM panel: a `vm configure` command with the settings of
    /// the selected profile, to edit and run. A profile whose configuration
    /// cannot be read has no settings to offer; its detail says why instead.
    pub fn edit_settings(&mut self) {
        let Some(row) = self.selected() else {
            return;
        };
        if row["configurationError"].is_string() {
            self.show_row_detail(&row);
            return;
        }
        if row["platform"] == Platform::Wsl.name() {
            self.warn("the settings of a WSL distribution are those of wsl.exe");
            return;
        }
        if is_service(&row) {
            self.warn(format!(
                "vm apply changes the settings of a service: edit its definition file, then :vm apply --profile {} --file <path>",
                row["name"].as_str().unwrap_or("<name>")
            ));
            return;
        }
        self.input = Some((
            ':',
            format!(
                "vm configure --profile {} --cpu {} --memory {} --disk {}",
                row["name"].as_str().unwrap_or("default"),
                row["cpus"],
                row["memoryMiB"].as_u64().unwrap_or(4096) / 1024,
                row["diskGiB"]
            ),
        ));
    }
    pub fn accept(&mut self, result: Result<Value>) {
        if let Ok(value) = &result {
            if value["type"] == "runtimeStatus" {
                self.runtime = value["data"].clone();
                return;
            }
            if value["type"] == "log" {
                let text = self.detail.get_or_insert_with(String::new);
                text.push_str(value["text"].as_str().unwrap_or_default());
                if text.len() > 1024 * 1024 {
                    let mut split = text.len() - 1024 * 1024;
                    while !text.is_char_boundary(split) {
                        split += 1;
                    }
                    text.drain(..split);
                }
                return;
            }
            if value["ended"] == true {
                self.loading = false;
                self.refreshing = false;
                self.notify("Log stream ended");
                return;
            }
        }
        self.loading = false;
        self.refreshing = false;
        match result {
            Ok(value) if value.is_array() => {
                let initial = self.data.is_null();
                let identity = self.selected().and_then(|row| identity(&row));
                self.stale = false;
                self.data = value;
                self.selected = if initial {
                    (!self.rows().is_empty()).then_some(0)
                } else {
                    identity.and_then(|key| self.find_identity(&key))
                };
                self.follow_row_detail();
                self.clear_message();
            }
            Ok(value) => {
                // A detail that arrives is shown, not kept behind the help.
                self.help = false;
                if let Some((text, lines)) = service_log(&value) {
                    self.detail = Some(text);
                    // The selection can have moved since it was asked for, and
                    // the title and the keys are those of the selected row.
                    let is_of = |row: &&Value| is_service(row) && row["name"] == value["profile"];
                    if !self.rows().iter().any(is_of) && !self.filter.is_empty() {
                        self.clear_filter();
                    }
                    if self.data.is_array() {
                        self.selected = self.rows().iter().position(is_of);
                    }
                    // The last lines are the ones asked for: ten of them stay
                    // in view, and more when none is wrapped.
                    self.scroll = u16::try_from(lines.saturating_sub(10)).unwrap_or(u16::MAX);
                    self.clear_message();
                    return;
                }
                self.detail = Some(
                    value["yaml"]
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| serde_json::to_string_pretty(&value).unwrap()),
                );
                self.clear_message();
            }
            Err(error) if error.code == VM_NOT_READY => {
                // Docker lists nothing until the VM is ready. Old rows would
                // look live, so drop them and show how to start the VM.
                self.data = Value::Null;
                self.stale = true;
                self.fail(error);
            }
            Err(error) => {
                // The rows stay visible and are marked stale where they are
                // drawn; actions on them are refused until a read succeeds.
                self.stale = true;
                self.fail(error);
            }
        }
    }
    pub fn enter(&mut self) -> Result<Option<Request>> {
        let Some(row) = self.selected() else {
            return Ok(None);
        };
        match self.view_request().operation().as_str() {
            "k8s contexts list" => {
                self.invalidate_results();
                self.request.context = row["name"].as_str().map(String::from);
                self.request.namespace = row["namespace"].as_str().map(String::from);
                self.view("pods").map(Some)
            }
            "k8s namespaces list" => {
                self.invalidate_results();
                self.request.namespace = row["metadata"]["name"].as_str().map(String::from);
                self.view("pods").map(Some)
            }
            "vm list" => {
                self.discard_picker();
                self.request.profile = row["name"].as_str().map(String::from);
                self.show_row_detail(&row);
                Ok(None)
            }
            "vm access" | "docker images list" | "docker volumes list" | "docker networks list" => {
                self.show_row_detail(&row);
                Ok(None)
            }
            _ => self.action("inspect").map(Some),
        }
    }
    /// Shows the detail of `row` of the list, and keeps it current: each
    /// list that arrives makes it again ([`Self::follow_row_detail`]). A row
    /// without an identity cannot be found again; its detail stays as it is.
    fn show_row_detail(&mut self, row: &Value) {
        let operation = self.view_request().operation();
        let text = if is_service(row) && !row["configurationError"].is_string() {
            service_detail(row, self.data.as_array().map_or(&[], Vec::as_slice))
        } else {
            row_detail_text(&operation, row)
        };
        self.row_detail = identity(row).map(|row| RowDetail {
            row,
            shown: text.clone(),
        });
        self.detail = Some(text);
    }
    /// Whether the open detail is made of a row of the list, so that each
    /// refresh of the list changes it: the periodic refresh runs under it.
    /// Any other detail, such as an inspect or the answer of a dry run, is
    /// a result of its own that no refresh of the list changes.
    pub fn detail_follows_rows(&self) -> bool {
        self.row_detail
            .as_ref()
            .is_some_and(|detail| self.detail.as_deref() == Some(detail.shown.as_str()))
    }
    /// Whether, as far as this state goes, the periodic refresh may read the
    /// view again now: no read runs, nothing waits for the user's answer or
    /// input, and what is shown is what such a read changes, the rows or a
    /// detail made of one of them. A change that runs does not stop it.
    pub fn may_refresh_in_background(&self) -> bool {
        !self.loading
            && !self.refreshing
            && self.pending.is_none()
            && self.pending_native.is_none()
            && self.input.is_none()
            && (self.detail.is_none() || self.detail_follows_rows())
    }
    /// Makes the open row detail again from the list that just arrived. It
    /// follows the selected row, which the refresh kept by its identity,
    /// because the keys of the detail act on that row. A row that is gone
    /// leaves what was read last under [`ROW_GONE`], and the detail stops
    /// following: no refresh selects a row again on its own.
    fn follow_row_detail(&mut self) {
        if !self.detail_follows_rows() {
            self.row_detail = None;
            return;
        }
        let detail = self.row_detail.take().expect("a detail that follows a row");
        match self
            .selected()
            .filter(|row| identity(row).as_ref() == Some(&detail.row))
        {
            Some(row) => self.show_row_detail(&row),
            None => self.detail = Some(format!("{ROW_GONE}\n\n{}", detail.shown)),
        }
    }
}

/// The detail that Enter shows of a row of the list `operation`.
fn row_detail_text(operation: &str, row: &Value) -> String {
    match operation {
        "vm list" if row["platform"] == Platform::Wsl.name() => {
            format!("Distribution: {}\nDefault: {}", label(row), row["default"])
        }
        "vm list" => profile_detail(row),
        "vm access" => access_detail(row),
        _ => serde_json::to_string_pretty(row).unwrap(),
    }
}

// Paths and Docker names must not inject extra lines into a row or detail.
fn access_text(value: &Value) -> String {
    value.as_str().unwrap_or("-").escape_debug().to_string()
}

fn access_workspace(row: &Value) -> String {
    match row["workspaceStatus"].as_str() {
        Some("verified") => access_text(&row["workspace"]),
        Some("unverified") => format!("unverified  {}", access_text(&row["workspace"])),
        _ if row["match"] == "sharedDirectory" => "shared directory match".into(),
        _ => "no workspace".into(),
    }
}

fn access_label(row: &Value) -> String {
    let summary = if row["configurationError"] == true {
        "unreadable configuration".to_owned()
    } else {
        let resources = &row["resources"];
        let count = if resources["errors"].as_object().is_some_and(|errors| !errors.is_empty()) {
            "  query errors".into()
        } else if let Some(items) = resources["containers"].as_array() {
            format!("  Containers: {}", items.len())
        } else {
            String::new()
        };
        format!("{} CPU  {} MiB  {} GiB disk  Docker {}{count}",
            row["cpus"], row["memoryMiB"], row["diskGiB"], access_text(&row["dockerStatus"]))
    };
    format!("{}  {}\n  {}  {summary}",
        access_text(&row["name"]), access_workspace(row), access_text(&row["state"]))
}

fn access_detail(row: &Value) -> String {
    let mut text = format!("Workspace: {}\n", access_workspace(row));
    if row["configurationError"] == true {
        return format!("{text}Profile: {}\nVM: {}\nConfiguration: unreadable",
            access_text(&row["name"]), access_text(&row["state"]));
    }
    text.push_str(&profile_detail(row));
    text.push_str(&format!("\nDocker socket: {}\n\nConfigured shares:",
        access_text(&row["dockerSocket"])));
    let shares = row["sharedDirectories"].as_array().map_or(&[][..], Vec::as_slice);
    if shares.is_empty() {
        text.push_str(" none");
    }
    for share in shares {
        let mode = if share["writable"] == true { "read/write" } else { "read-only" };
        text.push_str(&format!("\n  {mode}  {} → {}",
            access_text(&share["hostPath"]), access_text(&share["guestPath"])));
    }
    let resources = &row["resources"];
    if resources.is_null() {
        return format!("{text}\n\nDocker resources: not queried");
    }
    if let Some(errors) = resources["errors"].as_object() {
        for (kind, code) in errors {
            text.push_str(&format!("\n{} query failed: {}", kind.escape_debug(), access_text(code)));
        }
    }
    for (key, label) in [("containers", "Containers"), ("images", "Images"),
                         ("volumes", "Volumes"), ("networks", "Networks")] {
        let Some(items) = resources[key].as_array() else { continue };
        text.push_str(&format!("\n\n{label}: {}", items.len()));
        for item in items {
            let names = item["names"].as_array().or_else(|| item["tags"].as_array());
            let name = match names {
                Some(names) if !names.is_empty() => names.iter().map(access_text).collect::<Vec<_>>().join(", "),
                _ if item["name"].as_str().is_some_and(|s| !s.is_empty()) => access_text(&item["name"]),
                _ => access_text(&item["id"]),
            };
            text.push_str(&format!("\n  {name}"));
            if key == "containers" {
                text.push_str(&format!("  {}  {}", access_text(&item["state"]), access_text(&item["image"])));
            }
        }
    }
    text
}

/// The detail of a row of the VM panel. A profile whose configuration cannot
/// be read has no settings to show: the detail says why and where the file
/// is, because every operation on the profile is refused until it reads.
fn profile_detail(row: &Value) -> String {
    // Keep the state reported by the VM on one line, also in vm access.
    let value = |key: &str| row[key].as_str().map_or_else(|| row[key].to_string(), |s| s.escape_debug().to_string());
    if let Some(error) = row["configurationError"].as_str() {
        return format!(
            "{}: {}\n{}: {}\nConfiguration: cannot be read: {error}\nFile: {}/config.yaml\n\n{}",
            if is_service(row) { "Service" } else { "Profile" },
            value("name"),
            if CURRENT == Platform::MacVm { "VM" } else { "State" },
            value("state"),
            row["directory"].as_str().unwrap_or("~/.hamn/<profile>"),
            if is_service(row) && CURRENT != Platform::MacVm {
                "Start and reset are refused until the file is corrected. t stops the service, and X deletes it with its data volume."
            } else if is_service(row) {
                "Start, reset and delete are refused until the file is corrected. t stops the service, and X deletes it with every disk."
            } else {
                "Start, stop, delete and settings are refused until the file is corrected."
            }
        );
    }
    // The keys that act on the profile are the hints above the view.
    let mut detail = format!(
        "Profile: {}\nVM: {}\nDocker: {}\nCPU: {}\nMemory: {} MiB\nDisk: {} GiB",
        value("name"),
        value("state"),
        value("dockerStatus"),
        value("cpus"),
        value("memoryMiB"),
        value("diskGiB")
    );
    // A damaged guest disk is a state of its own: starting cannot repair it.
    match guest_disk_problem(row) {
        Some((true, evidence)) => detail.push_str(&format!(
            "\nGuest disk: damaged\nEvidence: {evidence}\n\nStarting the VM cannot repair this disk; x deletes it and everything in the VM, and the next start creates a new one."
        )),
        Some((false, evidence)) => detail.push_str(&format!(
            "\nGuest disk: not known to be damaged\nEvidence: {evidence}"
        )),
        None => {}
    }
    // Why the last run ended, until the next start.
    match guest_kernel_panic(row) {
        Some(panic) if panic.panicked => detail.push_str(&format!(
            "\nGuest kernel: panicked\nPanicked at: {}\nReason: {}\n\nThe panic report is in logs/serial.log (logs/serial.previous.log after the next start); s starts the VM.",
            panic.at.as_deref().unwrap_or("unknown"),
            if panic.detail.is_empty() { "no reason printed" } else { &panic.detail }
        )),
        Some(panic) => detail.push_str(&format!(
            "\nGuest kernel: last panic record cannot be read\nEvidence: {}",
            panic.detail
        )),
        None => {}
    }
    detail
}

/// The answer of `vm logs` as text, with its number of lines.
fn service_log(value: &Value) -> Option<(String, usize)> {
    let lines = value["lines"].as_array().filter(|_| value["truncated"].is_boolean())?;
    let mut text = String::new();
    if value["truncated"] == true {
        text.push_str("(earlier lines are left out)\n");
    }
    if lines.is_empty() {
        text.push_str("The service has printed nothing.");
    }
    for line in lines {
        // A line of the guest cannot add another one.
        text.push_str(&line.as_str().unwrap_or_default().replace(['\n', '\r'], " "));
        text.push('\n');
    }
    Some((text, lines.len()))
}

/// A time of a service, milliseconds since 1970, in UTC.
fn service_time(value: &Value) -> Option<String> {
    let time = jiff::Timestamp::from_millisecond(value.as_i64()?).ok()?;
    Some(time.strftime("%Y-%m-%dT%H:%M:%SZ").to_string())
}

fn service_image(row: &Value) -> String {
    let image = &row["image"];
    match image["reference"].as_str() {
        Some(reference) => single_line(reference),
        None => format!("built from {}", single_line(image["build"]["context"].as_str().unwrap_or("-"))),
    }
}

/// How the last wake of a service failed, or None when it did not. The
/// sentence can quote the guest, up to 4 KiB, so it is put on one line.
fn service_failure(row: &Value) -> Option<String> {
    let last = &row["lastResult"];
    if let Some(error) = last["error"].as_str() {
        return Some(format!("last result unreadable: {}", single_line(error)));
    }
    let word = match last["result"].as_str()? {
        "refused" => "refused",
        "failed" => "failed",
        _ => return None,
    };
    Some(format!("last start {word}: {}", single_line(last["message"].as_str().unwrap_or_default())))
}

/// A service that is a container and not a VM: only its row names an engine,
/// or `null` when that is not known.
fn is_container(row: &Value) -> bool {
    row.get("engine").is_some()
}

/// Why a service cannot be woken now, or None when it can, is on, or nobody
/// looked, because that would have started something.
fn service_wake_refusal(row: &Value) -> Option<String> {
    let wake = &row["wake"];
    if let Some(error) = wake["error"].as_str().filter(|error| *error != "notChecked") {
        return Some(format!("limits unreadable: {}", single_line(error)));
    }
    (wake["admitted"] == false).then(|| {
        let reasons: Vec<_> = wake["reasons"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        format!("refused now: {}", reasons.join(", "))
    })
}

fn service_label(row: &Value) -> String {
    let word = |key: &str| row[key].as_str().unwrap_or("-");
    let mut text = format!("{}  Service  {}  {}  {}", word("name"), word("state"),
        row["address"].as_str().unwrap_or("services only"), service_image(row));
    // Before the rest, which a narrow screen cuts: why it is closed or unknown.
    if let Some(reason) = row["reason"].as_str() {
        text.push_str(&format!("  {}", single_line(reason)));
    }
    match row["openConnections"].as_u64() {
        Some(1) => text.push_str("  1 connection"),
        Some(count) if count > 1 => text.push_str(&format!("  {count} connections")),
        _ => {}
    }
    for problem in [service_wake_refusal(row).map(|text| format!("wake {text}")), service_failure(row)].into_iter().flatten() {
        text.push_str("  ");
        text.push_str(&problem);
    }
    text
}

/// The detail of a service. rows is the list it is in, which knows the state
/// of its targets and who connects to it.
fn service_detail(row: &Value, rows: &[Value]) -> String {
    let text = |value: &Value| value.as_str().map(single_line);
    let connects = |row: &Value| -> Vec<String> {
        row["connects"].as_array().into_iter().flatten().filter_map(text).collect()
    };
    let name = text(&row["name"]).unwrap_or_default();
    let container = is_container(row);
    let from = if container {
        text(&row["engine"]["place"]).unwrap_or_else(|| "-".into())
    } else {
        format!("Docker of profile {}", text(&row["image"]["profile"]).unwrap_or_else(|| "-".into()))
    };
    // What the engine does not keep to, with what applies in its place.
    let limit = |setting: &str| {
        let told = row["notApplied"].as_array().into_iter().flatten().find(|entry| entry["setting"] == setting);
        match told.map(|entry| text(&entry["applied"])) {
            None => String::new(),
            Some(_) if setting == "swap" => " and swap".into(),
            Some(None) => " (not applied)".into(),
            Some(Some(applied)) => format!(" ({applied} applied)"),
        }
    };
    let mut detail = format!(
        "Service: {name}\nState: {}{}\nAddress: {}\nPort: {}\nImage: {}\nImage ID: {}\n{}: {from}\nCPU: {}{}\nMemory: {} MiB{}\nRoot disk: {} GiB{}",
        text(&row["state"]).unwrap_or_default(),
        text(&row["reason"]).map(|reason| format!(", {reason}")).unwrap_or_default(),
        text(&row["address"]).unwrap_or_else(|| "none; only services connect to it".into()),
        row["port"],
        service_image(row),
        text(&row["image"]["id"]).unwrap_or_else(|| "-".into()),
        if container { "Docker Engine" } else { "Image from" },
        row["cpus"], limit("cpus"), row["memoryMiB"], limit("swap"), row["rootGiB"], limit("rootGiB"),
    );
    let mut add = |key: &str, value: String| detail.push_str(&format!("\n{key}: {value}"));
    if row["data"].is_object() {
        add(if container { "Data volume" } else { "Data disk" }, format!("{} GiB{} at {}, {}", row["data"]["sizeGiB"],
            limit("data.sizeGiB"), text(&row["data"]["mountPoint"]).unwrap_or_default(), text(&row["data"]["path"]).unwrap_or_default()));
    }
    add("Sleeps", match row["idleSeconds"].as_u64() {
        Some(seconds) => format!("after {seconds} s without a connection"),
        None => "never".into(),
    });
    add("At login", if row["atLogin"] == true { "opens" } else { "stays stopped" }.into());
    if let Some(open) = row["openConnections"].as_u64() {
        add("Open connections", open.to_string());
    }
    for (key, label) in [("readySinceMs", "Ready since"), ("lastActivityMs", "Last activity")] {
        if let Some(time) = service_time(&row[key]) {
            add(label, time);
        }
    }
    let targets = connects(row);
    if !targets.is_empty() {
        let states: Vec<_> = targets.iter().map(|target| {
            let state = rows.iter().find(|row| is_service(row) && row["name"] == target.as_str())
                .and_then(|row| row["state"].as_str()).unwrap_or("missing");
            format!("{target} ({state})")
        }).collect();
        add("Connects to", states.join(", "));
    }
    let users: Vec<_> = rows.iter().filter(|row| connects(row).contains(&name))
        .filter_map(|row| text(&row["name"])).collect();
    if !users.is_empty() {
        add("Used by", users.join(", "));
    }
    if let Some(refusal) = service_wake_refusal(row) {
        add("Wake", refusal);
    } else if row["wake"]["admitted"] == true {
        add("Wake", format!("{} has room for it now", if container { "this computer" } else { "the Mac" }));
    } else if row["wake"]["error"] == "notChecked" {
        let why = text(&row["wake"]["reason"]).map(|why| format!("; now it was not, since {why}")).unwrap_or_default();
        add("Wake", format!("whether there is room for it is looked at when it starts{why}"));
    }
    let left: Vec<_> = row["left"]["containers"].as_array().into_iter().flatten().filter_map(text).collect();
    if !left.is_empty() {
        add("Still running", format!("{}; stop ends it", left.join(", ")));
    } else if row["left"]["error"].is_string() {
        let why = if row["engine"].is_null() {
            "its Docker Engine is not known"
        } else if CURRENT == Platform::Wsl {
            "hamn does not ask an engine on Windows for this"
        } else {
            "the Docker Engine did not tell"
        };
        add("Still running", format!("not checked, {why}"));
    }
    // Of an address that is not open the record names who opened it last.
    if let Some(holder) = text(&row["openedBy"]).filter(|_| row["state"] != "closed" && row["state"] != "stopped") {
        add("Address held by", if holder == "resident" {
            "hamn service-host; when it ends, no service wakes until the next vm start".into()
        } else {
            holder
        });
    }
    if let Some(time) = service_time(&row["rootDiskLostMs"]) {
        add("Files outside the data volume lost at", time);
    }
    if let Some(error) = text(&row["recordError"]) {
        add("Records", format!("cannot be read: {error}"));
    }
    let last = &row["lastResult"];
    if let Some(error) = text(&last["error"]) {
        add("Last result", format!("cannot be read: {error}"));
    } else if last.is_object() {
        add("Last result", text(&last["result"]).unwrap_or_default());
        if let Some(time) = service_time(&last["timeMs"]) {
            add("Last result at", time);
        }
        add("Reason", format!("{} ({})", text(&last["message"]).unwrap_or_default(), text(&last["reason"]).unwrap_or_default()));
        if let Some(failures) = last["failures"].as_u64().filter(|count| *count > 0) {
            add("Failures in a row", failures.to_string());
        }
    }
    detail
}

// Identity is independent of row order and mutable status/resourceVersion.
// Missing or ambiguous identities cannot preserve a selection across refresh.
fn identity(row: &Value) -> Option<Vec<String>> {
    let value = |key: &Value| key.as_str().filter(|s| !s.is_empty()).map(String::from);
    if row.get("metadata").is_some() {
        return Some(vec![
            "kubernetes".into(),
            value(&row["metadata"]["uid"])?,
            value(&row["metadata"]["namespace"]).unwrap_or_default(),
            value(&row["metadata"]["name"])?,
        ]);
    }
    if let Some(id) = value(&row["ID"]).or_else(|| value(&row["Id"])) {
        return Some(vec![
            "docker".into(),
            id,
            value(&row["Repository"]).unwrap_or_default(),
            value(&row["Tag"]).unwrap_or_default(),
        ]);
    }
    let name = value(&row["name"]).or_else(|| value(&row["Name"]))?;
    Some(vec![
        // A service and a WSL distribution can have one name.
        value(&row["environmentKind"]).or_else(|| value(&row["platform"])).unwrap_or_default(),
        name,
    ])
}

pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

fn label(value: &Value) -> String {
    if value.get("workspaceStatus").is_some() {
        return access_label(value);
    }
    let name = value["name"]
        .as_str()
        .or_else(|| value["metadata"]["name"].as_str())
        .or_else(|| value["Name"].as_str())
        .or_else(|| value["Names"].as_str())
        .or_else(|| value["Repository"].as_str())
        .or_else(|| value["ID"].as_str())
        .or_else(|| value["Names"][0].as_str())
        .or_else(|| value["RepoTags"][0].as_str())
        .or_else(|| value["Id"].as_str())
        .unwrap_or("-");
    let status = value["reason"]
        .as_str()
        .or_else(|| {
            value["state"]
                .as_str()
                .or_else(|| value["State"].as_str())
                .or_else(|| value["Status"].as_str())
                .or_else(|| value["status"]["phase"].as_str())
        })
        .unwrap_or("");
    if value["platform"] == Platform::Wsl.name() {
        let availability = if value["targetable"] == true { "" } else { "  start/stop unavailable" };
        return clean(&format!("{name}  WSL {}  {status}{availability}", value["wslVersion"]));
    }
    // A Service of Kubernetes has its name in `metadata`.
    if is_service(value) && value["name"].is_string() && !value["configurationError"].is_string() {
        return clean(&service_label(value));
    }
    let docker = match guest_disk_problem(value) {
        Some((true, _)) => format!(
            "{}  guest disk damaged",
            value["dockerStatus"].as_str().unwrap_or("")
        ),
        _ => value["dockerStatus"].as_str().unwrap_or("").to_owned(),
    };
    let docker = match guest_kernel_panic(value) {
        Some(panic) if panic.panicked => format!("{docker}  guest kernel panicked"),
        _ => docker,
    };
    // A Hamn profile whose config.yaml cannot be read is listed with the
    // state of its VM and this reason, in the VM panel and in the picker.
    let status = match value["configurationError"].as_str() {
        Some(error) => format!("{status}  unreadable configuration: {error}"),
        None => status.to_owned(),
    };
    if let Some(kind) = value["environmentKind"].as_str() {
        return clean(&match kind {
            "docker" => format!(
                "{name}  Docker context  {}  {status}",
                value["endpoint"].as_str().unwrap_or("")
            ),
            "hamn" => format!("{name}  Hamn profile  {status}  {docker}"),
            _ => format!("{name}  {status}"),
        });
    }
    clean(&format!("{name}  {status}  {docker}"))
}

fn host_target() -> String {
    match crate::platform::host_endpoint(CURRENT, std::env::var_os("DOCKER_HOST").as_deref()) {
        Ok(endpoint) => format!("Host Docker Engine ({endpoint})"),
        Err(_) => "Host Docker Engine (invalid DOCKER_HOST)".into(),
    }
}

fn confirmation(request: &Request, width: u16) -> Vec<String> {
    let mut text = format!("Confirm {}\n", request.operation());
    if request.host_engine {
        text.push_str(&format!("Target: {}\n", host_target()));
    }
    let profile = match CURRENT {
        Platform::MacVm => "Profile",
        Platform::LinuxHost => "Service",
        Platform::Wsl if request.service || matches!(request.operation().as_str(), "vm apply" | "vm reset" | "vm delete") => "Service",
        Platform::Wsl => "WSL distribution",
    };
    for (key, value) in [
        (profile, &request.profile),
        ("Workspace", &request.workspace),
        ("Context", &request.context),
        ("Namespace", &request.namespace),
        ("Name", &request.name),
        ("UID", &request.uid),
        ("Kubeconfig", &request.kubeconfig),
        ("Output path", &request.path),
        ("Definition file", &request.file),
        ("Manifest", &request.manifest),
    ] {
        if let Some(value) = value {
            text.push_str(&format!("{key}: {value:?}\n"));
        }
    }
    if request.start {
        text.push_str("Starts the service: yes\n");
    }
    for (key, value) in [
        ("CPU", request.cpu),
        ("Memory GiB", request.memory),
        ("Disk GiB", request.disk),
    ] {
        if let Some(value) = value {
            text.push_str(&format!("{key}: {value}\n"));
        }
    }
    text.push_str(&format!(
        "\nImpact: {}\n\ny = execute; Esc / n = cancel",
        request.impact()
    ));
    wrap_lines(&text, width)
}

fn wrap_lines(text: &str, width: u16) -> Vec<String> {
    let mut lines = Vec::new();
    for line in clean(&text).lines() {
        let mut current = String::new();
        let mut columns = 0;
        for c in line.chars() {
            let size = ratatui::text::Line::raw(c.to_string()).width();
            if columns + size > usize::from(width) && !current.is_empty() {
                lines.push(std::mem::take(&mut current));
                columns = 0;
            }
            current.push(c);
            columns += size;
        }
        lines.push(current);
    }
    lines
}

/// On Windows one name can be that of a service and of a distribution. A command
/// means the service while there is one, and otherwise ends the distribution with
/// all that runs in it.
pub fn still_confirmed(request: &Request, platform: Platform, is_service: impl Fn(&str) -> bool) -> Result<()> {
    let Some(name) = request.profile.as_deref().filter(|_| platform == Platform::Wsl) else { return Ok(()) };
    if matches!(request.operation().as_str(), "vm start" | "vm stop") && request.service != is_service(name) {
        let [confirmed, now] = if request.service { ["service", "distribution"] } else { ["distribution", "service"] };
        let text = format!("{name} was confirmed as a {confirmed} and would now be a {now}; look at the list again");
        return Err(Failure::new("conflict", text));
    }
    Ok(())
}
pub fn confirmation_visible(request: &Request, area: ratatui::layout::Rect) -> bool {
    area.width >= 20
        && area.height >= 8
        && confirmation(request, area.width - 2).len() <= usize::from(area.height - 2)
}

fn native_confirmation(action: &crate::native_actions::Action) -> String {
    format!(
        "Confirm {}\n\nThis changes the selected resource through the installed CLI.\nCancellation does not undo an applied change.\n\ny = execute; n / Esc = cancel",
        action.description
    )
}
pub fn native_confirmation_visible(
    action: &crate::native_actions::Action,
    area: ratatui::layout::Rect,
) -> bool {
    area.width >= 20
        && area.height >= 8
        && wrap_lines(&native_confirmation(action), area.width - 2).len()
            <= usize::from(area.height - 2)
}
/// The text of a confirmation in the style of a detail, its first line bold:
/// what is confirmed.
fn confirmation_lines(text: &str) -> Vec<Line<'static>> {
    let mut lines = crate::tui_detail::lines(text);
    if let Some(first) = lines.first_mut() {
        first.style = first.style.add_modifier(Modifier::BOLD);
    }
    lines
}

/// A confirmation covers the screen; a deletion is framed in red.
fn confirm_block(title: &'static str, danger: bool) -> Block<'static> {
    Block::bordered()
        .title(Line::styled(
            format!(" {title} "),
            Style::default().add_modifier(Modifier::BOLD),
        ))
        .border_style(Style::default().fg(if danger { Color::Red } else { Color::Yellow }))
}

/// Lines of styled text broken at `width` columns, character by character as
/// [`wrap_lines`] breaks text, so the height of a header is known before it
/// is drawn. Control characters become spaces.
fn wrap_spans(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let mut wrapped = Vec::new();
    for line in lines {
        let mut current: Vec<Span<'static>> = Vec::new();
        let mut used = 0;
        for span in line.spans {
            let mut text = String::new();
            for c in span.content.chars() {
                let c = if c.is_control() { ' ' } else { c };
                let size = Line::raw(c.to_string()).width();
                if used + size > width && used > 0 {
                    if !text.is_empty() {
                        current.push(Span::styled(std::mem::take(&mut text), span.style));
                    }
                    wrapped.push(Line::from(std::mem::take(&mut current)));
                    used = 0;
                }
                text.push(c);
                used += size;
            }
            if !text.is_empty() {
                current.push(Span::styled(text, span.style));
            }
        }
        wrapped.push(Line::from(current));
    }
    wrapped
}

fn field(name: &str, value: String) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{name}: "), theme::label()),
        Span::styled(value, theme::value()),
    ])
}

/// The header's account of the target: what the view reads, whether it
/// answered, and changes that are running or whose outcome is unknown.
/// The first lines are wrapped at `width`, beside the keys; the second,
/// which can be long, such as a kubeconfig path, at `full_width` under them.
fn info_lines(state: &State, width: u16, full_width: u16) -> (Vec<Line<'static>>, Vec<Line<'static>>) {
    let mut lines = Vec::new();
    match state.workspace {
        Workspace::Containers if state.access.is_some() => {
            let request = state.view_request();
            lines.push(field("VM access", match (&request.profile, &request.workspace) {
                (Some(profile), _) => format!("profile {profile}"),
                (_, Some(path)) => format!("workspace {}", path.escape_debug()),
                _ => "all profiles".into(),
            }));
            lines.push(Line::styled("Configured capacity and shares · live Docker lists", theme::dim()));
        }
        Workspace::Containers if state.environment_picker => {
            let prompt = match CURRENT {
                Platform::MacVm => "Choose a Hamn profile or Docker context",
                Platform::LinuxHost => "Choose a Docker context",
                Platform::Wsl => "Choose a WSL distribution or Docker context",
            };
            lines.push(Line::styled(prompt, theme::value()));
            lines.push(Line::styled("Enter selects the environment; Esc cancels", theme::dim()));
        }
        Workspace::Containers => lines.push(field(
            "Environment",
            if state.vm_panel() && CURRENT == Platform::Wsl {
                "services and WSL distributions".into()
            } else if state.vm_panel() && CURRENT == Platform::LinuxHost {
                if state.detail.is_some() || state.data.as_array().is_some_and(|rows| !rows.is_empty()) {
                    "services, containers of this computer's Docker Engine".into()
                } else {
                    "Hamn manages no VM on Linux".into()
                }
            } else if state.hamn_environment() {
                format!("Hamn profile {}", state.request.profile.as_deref().unwrap_or("default"))
            } else if CURRENT != Platform::MacVm && state.native.is_some() {
                scope(state).map(|c| format!("Docker context {c}")).unwrap_or_else(|| "Docker CLI".into())
            } else if CURRENT != Platform::MacVm && state.docker_context.is_none() {
                host_target()
            } else {
                state
                    .docker_context
                    .as_ref()
                    .map(|c| format!("Docker context {c}"))
                    .unwrap_or_else(|| "Explicit Docker CLI target".into())
            },
        )),
        Workspace::Kubernetes => {
            lines.push(field(
                "Context",
                state.request.context.as_deref().unwrap_or("choose a context").into(),
            ));
            lines.push(field(
                "Namespace",
                if state.request.all_namespaces {
                    "all namespaces".into()
                } else {
                    state.request.namespace.as_deref().unwrap_or("default").into()
                },
            ));
        }
    }
    let hamn_view = state.workspace == Workspace::Containers
        && state.native.as_ref().is_some_and(|i| i.hamn_profile.is_some())
        && !state.runtime.is_null();
    let mut wrapped = wrap_spans(std::mem::take(&mut lines), width);
    // Why the status is unavailable is a sentence: it takes the full width.
    let mut reason_lines = Vec::new();
    if hamn_view {
        let vm_line = |vm: String, docker: Span<'static>| {
            Line::from(vec![
                Span::styled("VM: ", theme::label()),
                Span::styled(vm, theme::value()),
                Span::styled(" | ", theme::dim()),
                Span::styled("Docker: ", theme::label()),
                docker,
            ])
        };
        // A status that could not be read observed neither the VM nor
        // Docker: the header says so and gives the reason below. The reason
        // gets two lines before it is cut. The rule that a configuration
        // breaks is the end of its sentence, after the name of the profile,
        // and has to stay readable at 80 columns.
        match state.runtime["statusError"].as_str() {
            Some(failure) => {
                let unavailable = Span::styled("status unavailable", theme::level(Level::Warning));
                wrapped.extend(wrap_spans(vec![vm_line("status unavailable".into(), unavailable)], width));
                let reason = at_most_two_lines(&format!("Status: {failure}"), full_width);
                for (index, line) in reason.into_iter().enumerate() {
                    reason_lines.push(match line.strip_prefix("Status: ").filter(|_| index == 0) {
                        Some(rest) => Line::from(vec![
                            Span::styled("Status: ", theme::label()),
                            Span::styled(rest.to_owned(), theme::level(Level::Warning)),
                        ]),
                        None => Line::styled(line, theme::level(Level::Warning)),
                    });
                }
            }
            None => {
                let (docker, level) = if is_service(&state.runtime) {
                    ("None, this is a service", Level::Warning)
                } else { match state.runtime["dockerStatus"].as_str().unwrap_or("unavailable") {
                    "ready" => ("Available", Level::Info),
                    "preparing" => ("Docker connection preparing", Level::Warning),
                    "recoveryRequired" => ("Recovery required", Level::Error),
                    _ => ("Connection unavailable", Level::Warning),
                } };
                let vm = state.runtime["state"].as_str().unwrap_or("not created").to_owned();
                wrapped.extend(wrap_spans(
                    vec![vm_line(vm, Span::styled(docker, theme::level(level)))],
                    width,
                ));
                // A damaged guest disk is why Docker is unavailable, and a start
                // cannot change that: the evidence follows at full width, and
                // the keys offer the reset of the disk instead of the start.
                if let Some((damaged, evidence)) = guest_disk_problem(&state.runtime) {
                    let (sentence, level) = if damaged {
                        (format!("Guest disk damaged: {evidence}"), Level::Error)
                    } else {
                        (format!("Guest disk not known to be damaged: {evidence}"), Level::Warning)
                    };
                    reason_lines.extend(
                        at_most_two_lines(&sentence, full_width)
                            .into_iter()
                            .map(|line| Line::styled(line, theme::level(level))),
                    );
                }
                // A kernel panic ended the VM's last run: why it is stopped.
                if let Some(panic) = guest_kernel_panic(&state.runtime) {
                    let (sentence, level) = guest_kernel_panic_sentence(&panic);
                    reason_lines.extend(
                        at_most_two_lines(&sentence, full_width)
                            .into_iter()
                            .map(|line| Line::styled(line, theme::level(level))),
                    );
                }
            }
        }
    }
    let side = std::mem::replace(&mut wrapped, reason_lines);
    let width = full_width;
    if let Some(command) = &state.native {
        let level = match state.connection_status.as_str() {
            "Available" => Level::Info,
            "Connecting" | "" => Level::Warning,
            status if status.starts_with("Waiting") => Level::Warning,
            _ => Level::Error,
        };
        lines.push(Line::from(vec![
            Span::styled("Target: ", theme::label()),
            Span::raw(clean(&command.target)),
            Span::styled(": ", theme::dim()),
            Span::styled(state.connection_status.clone(), theme::level(level)),
        ]));
    }
    if !state.uncertain.is_empty() {
        lines.push(Line::styled(
            format!(
                "outcomeUnknown: {} operation(s). ! shows targets; inspect before retry.",
                state.uncertain.len()
            ),
            theme::level(Level::Error),
        ));
    }
    wrapped.extend(wrap_spans(lines, width));
    // Full diagnostics belong in the scrollable log, not the fixed header.
    if !state.operation_status.is_empty() {
        let status = &state.operation_status;
        let summary = if wrap_lines(status, width).len() > 1 {
            format!(
                "{} … (! log)",
                wrap_lines(status, width.saturating_sub(10)).first().cloned().unwrap_or_default()
            )
        } else {
            status.clone()
        };
        wrapped.push(Line::styled(summary, theme::level(operation_level(status))));
    }
    (side, wrapped)
}

/// A sentence broken between words at `width`, cut after its second line
/// with an ellipsis: the header must leave room for the rows.
fn at_most_two_lines(text: &str, width: u16) -> Vec<String> {
    let words = |text: &str, width: u16| -> Vec<String> {
        wrap_words(Line::raw(text.to_owned()), width)
            .iter()
            .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
            .collect()
    };
    let mut lines = words(text, width);
    if lines.len() > 2 {
        let second = words(&lines[1], width.saturating_sub(2))
            .first()
            .cloned()
            .unwrap_or_default();
        lines.truncate(1);
        lines.push(format!("{second} …"));
    }
    lines
}

/// The scope of the rows, as k9s writes it after the resource: the
/// namespace, or the profile or context of Docker.
fn scope(state: &State) -> Option<String> {
    let invocation = state.native.as_ref()?;
    if let Some(profile) = &invocation.hamn_profile {
        return Some(profile.clone());
    }
    if invocation.target.contains("all namespaces") {
        return Some("all".into());
    }
    let names: &[&str] = if invocation.workspace == Workspace::Kubernetes {
        &["--namespace", "-n"]
    } else {
        &["--context", "-c"]
    };
    invocation.target.split("  ").find_map(|part| {
        names.iter().find_map(|name| {
            part.strip_prefix(&format!("{name} "))
                .or_else(|| part.strip_prefix(&format!("{name}=")))
                .map(String::from)
        })
    })
}

/// The view's place, for the crumbs: the resource, then what covers it.
fn crumbs(state: &State) -> Vec<String> {
    let resource = if state.environment_picker {
        "environments".into()
    } else if let Some(invocation) = &state.native {
        invocation.resource.clone().unwrap_or_else(|| "command".into())
    } else {
        let words = &state.view_request().words;
        words.get(words.len().saturating_sub(2)).cloned().unwrap_or_default()
    };
    let mut names = vec![resource];
    if state.help {
        names.push("help".into());
    } else if state.show_operation {
        names.push("operation log".into());
    } else if state.detail.is_some() {
        names.push("detail".into());
    }
    names
}

/// The title of the main view: `resource(scope)[count]`, the filter and
/// whether the rows are loading or stale.
fn title(state: &State) -> Line<'static> {
    let workspace = state.workspace;
    let mut spans = vec![Span::raw(" ")];
    if state.help {
        spans.push(Span::styled("Help", theme::key(workspace)));
    } else if state.show_operation {
        spans.push(Span::styled("Operation log", theme::key(workspace)));
    } else if state.detail.is_some() && state.vm_panel() {
        // Logs open for the selected row, which no Enter made the target. What
        // a typed command reads has no rows behind it.
        let row = state.selected();
        let profile = row.as_ref().and_then(|row| row["name"].as_str())
            .or(state.request.profile.as_deref()).unwrap_or("default");
        let kind = match CURRENT {
            Platform::MacVm => "Profile",
            Platform::LinuxHost => "Service",
            Platform::Wsl if row.as_ref().is_some_and(is_service) => "Service",
            Platform::Wsl => "WSL",
        };
        spans.push(Span::styled(format!("{kind} {}", clean(profile)), theme::key(workspace)));
    } else if state.detail.is_some() {
        spans.push(Span::styled("Detail", theme::key(workspace)));
    } else {
        let name = if state.environment_picker {
            "Container environments".into()
        } else if let Some(invocation) = &state.native {
            format!(
                "{} {}",
                invocation.program(),
                invocation.resource.as_deref().unwrap_or("command")
            )
        } else {
            state.view_request().operation()
        };
        spans.push(Span::styled(name, theme::key(workspace)));
        if let Some(scope) = scope(state) {
            spans.push(Span::styled(format!("({scope})"), theme::label()));
        }
        spans.push(Span::styled(format!("[{}]", state.rows().len()), theme::value()));
        if !state.filter.is_empty() {
            spans.push(Span::styled(
                format!(" </{}>", clean(&state.filter)),
                Style::default().fg(Color::Green),
            ));
        }
    }
    if state.loading {
        spans.push(Span::styled(" [loading]", theme::level(Level::Warning)));
    } else if state.stale && state.data.is_array() {
        // An empty list that could not be read again may be old as well.
        spans.push(Span::styled(" [stale]", theme::level(Level::Error)));
    }
    spans.push(Span::raw(" "));
    Line::from(spans)
}

/// Styled text broken at spaces where it can be, so that words stay whole;
/// only a word longer than the line is broken inside. The space at a break
/// is dropped.
fn wrap_words(line: Line<'static>, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width.max(1));
    let cells: Vec<(char, Style)> = line
        .spans
        .iter()
        .flat_map(|span| {
            let style = span.style;
            span.content
                .chars()
                .map(move |c| (if c.is_control() { ' ' } else { c }, style))
        })
        .collect();
    let size = |c: char| Line::raw(c.to_string()).width();
    let mut rows: Vec<&[(char, Style)]> = Vec::new();
    let mut start = 0;
    while start < cells.len() {
        let (mut end, mut used) = (start, 0);
        while end < cells.len() && used + size(cells[end].0) <= width {
            used += size(cells[end].0);
            end += 1;
        }
        if end < cells.len() {
            if let Some(space) = (start + 1..=end).rev().find(|&i| cells[i].0 == ' ') {
                rows.push(&cells[start..space]);
                start = space + 1;
                continue;
            }
            end = end.max(start + 1);
        }
        rows.push(&cells[start..end]);
        start = end;
    }
    if rows.is_empty() {
        rows.push(&[]);
    }
    rows.into_iter()
        .map(|row| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for &(c, style) in row {
                match spans.last_mut() {
                    Some(span) if span.style == style => span.content.to_mut().push(c),
                    _ => spans.push(Span::styled(c.to_string(), style)),
                }
            }
            Line::from(spans)
        })
        .collect()
}

/// The message area: an icon of its level, the message, what helps and
/// where the details are, in exactly two rows, so that the view above keeps
/// its height whether a message is shown or not. What does not fit goes
/// first: the hint, which `!` shows in full, then the end of the message,
/// cut where it is marked with `…`. The details key always stays.
fn message_lines(state: &State, width: u16) -> Vec<Line<'static>> {
    let mut lines = if state.message.is_empty() {
        Vec::new()
    } else {
        let message = Span::styled(
            format!("{} {}", theme::icon(state.message_level), clean(&state.message)),
            theme::level(state.message_level),
        );
        let hint = state
            .message_hint
            .map(|hint| Span::styled(format!(" — {hint}"), theme::dim()));
        let details = (state.message_is_failure && state.message_level == Level::Error)
            .then(|| Span::styled(" (! details)", theme::dim()));
        let fit = |spans: Vec<Span<'static>>| {
            Some(wrap_words(Line::from(spans), width)).filter(|rows| rows.len() <= MESSAGE_ROWS)
        };
        let whole = [Some(message.clone()), hint, details.clone()];
        let short = [Some(message.clone()), details.clone()];
        fit(whole.into_iter().flatten().collect())
            .or_else(|| fit(short.into_iter().flatten().collect()))
            .unwrap_or_else(|| cut_message(message, details, width))
    };
    lines.resize(MESSAGE_ROWS, Line::raw(""));
    lines
}

const MESSAGE_ROWS: usize = 2;

/// A message too long for the message area even without its hint: its
/// first rows, the last one cut to leave room for `…` and the details key.
fn cut_message(message: Span<'static>, details: Option<Span<'static>>, width: u16) -> Vec<Line<'static>> {
    let style = message.style;
    let mut rows = wrap_words(Line::from(message), width);
    rows.truncate(MESSAGE_ROWS);
    let last = rows.last_mut().expect("wrap_words returns at least one row");
    let room = usize::from(width).saturating_sub(1 + details.as_ref().map_or(0, Span::width));
    let mut kept = String::new();
    'fill: for span in &last.spans {
        for c in span.content.chars() {
            if Line::raw(format!("{kept}{c}")).width() > room {
                break 'fill;
            }
            kept.push(c);
        }
    }
    let cut = Span::styled(format!("{}…", kept.trim_end()), style);
    *last = Line::from([Some(cut), details].into_iter().flatten().collect::<Vec<_>>());
    rows
}

pub fn draw(frame: &mut Frame, state: &State) {
    let area = frame.area();
    if let Some(action) = &state.pending_native {
        let text = if native_confirmation_visible(action, area) {
            native_confirmation(action)
        } else {
            "Resize terminal to review the full target. Execution disabled. Esc cancels.".into()
        };
        frame.render_widget(
            Paragraph::new(confirmation_lines(&text))
                .wrap(Wrap { trim: false })
                .block(confirm_block("Hamn confirmation", action.description.contains("delete"))),
            area,
        );
        return;
    }
    if state.quit_confirmation {
        frame.render_widget(Paragraph::new("Cancel the active operation and exit?\nHamn will wait for rollback and resource cleanup.\ny = cancel then exit; n / Esc = keep working")
            .wrap(Wrap { trim: false }).block(confirm_block("Active operation", false)), area);
        return;
    }
    if let Some(pending) = &state.pending {
        let text = if confirmation_visible(pending, area) {
            confirmation(pending, area.width - 2).join("\n")
        } else {
            "Resize terminal to review the full target and impact.\nExecution disabled. Esc cancels.".into()
        };
        frame.render_widget(
            Paragraph::new(confirmation_lines(&text))
                .wrap(Wrap { trim: false })
                // A change that deletes data is framed in red, whatever its name.
                .block(confirm_block(
                    "Hamn confirmation",
                    pending.operation().ends_with("delete")
                        || pending.impact().to_lowercase().contains("delete"),
                )),
            area,
        );
        return;
    }
    let workspace = state.workspace;
    let hints = crate::tui_keys::hints(state);
    // As in k9s, wide terminals show the keys beside the target; narrow
    // ones keep the target at full width and list the keys under the view.
    let (info_width, header_hints, footer_hints) = if area.width >= 104 {
        let column = usize::from(theme::hint_grid_width(&hints, 1)).max(1);
        let columns = (usize::from(area.width - 60) / column).clamp(1, 4);
        let width = theme::hint_grid_width(&hints, columns);
        (area.width - width - 2, theme::hint_grid(&hints, workspace, width, 4), Vec::new())
    } else {
        (area.width, Vec::new(), theme::hint_flow(&hints, workspace, area.width, 2))
    };
    let (info, details) = info_lines(state, info_width, area.width);
    let beside = info.len().max(header_hints.len());
    let header_height = beside + details.len();
    let prompt_height = if state.input.is_some() { 3 } else { 0 };
    let message = message_lines(state, area.width);
    let fixed = 1 + header_height + prompt_height + footer_hints.len() + 1 + message.len();
    if area.width < 20 || fixed + 3 > usize::from(area.height) {
        frame.render_widget(
            Paragraph::new("Hamn: resize terminal to show the selected target. q exits.")
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let length = |n: usize| Constraint::Length(n as u16);
    let areas = Layout::vertical([
        Constraint::Length(1),
        length(header_height),
        length(prompt_height),
        Constraint::Min(3),
        length(footer_hints.len()),
        Constraint::Length(1),
        length(message.len()),
    ])
    .split(area);
    frame.render_widget(Paragraph::new(theme::tabs(workspace)), areas[0]);
    let header = Layout::vertical([length(beside), length(details.len())]).split(areas[1]);
    frame.render_widget(Paragraph::new(details), header[1]);
    if header_hints.is_empty() {
        frame.render_widget(Paragraph::new(info), header[0]);
    } else {
        let header = Layout::horizontal([Constraint::Length(info_width), Constraint::Min(0)])
            .spacing(2)
            .split(header[0]);
        frame.render_widget(Paragraph::new(info), header[0]);
        frame.render_widget(Paragraph::new(header_hints), header[1]);
    }
    if let Some((prefix, input)) = &state.input {
        let (name, keys, lead) = match (*prefix, &state.forward) {
            (':', _) => (
                " Command ".to_string(),
                " Enter runs · Tab completes · ↑/↓ history · Esc cancels ",
                ":".to_string(),
            ),
            (PORT_FORWARD, Some((invocation, row))) => (
                clean(&format!(
                    " Port-forward {}/{} — LOCAL:REMOTE ",
                    invocation.resource.as_deref().unwrap_or_default(),
                    row["metadata"]["name"].as_str().unwrap_or_default()
                )),
                " Enter starts · Esc cancels ",
                "ports ".to_string(),
            ),
            _ => (
                " Filter ".to_string(),
                " Enter keeps · Esc closes ",
                prefix.to_string(),
            ),
        };
        let text = format!("{lead}{}", clean(input));
        // The completion follows the cursor, dimmed, until Tab takes it.
        let completion = state.completion().map(|rest| clean(&rest)).unwrap_or_default();
        let mut prompt = Block::bordered()
            .border_style(theme::border(workspace))
            .title(Line::styled(name, theme::key(workspace)))
            .title(Line::styled(keys, theme::dim()).right_aligned());
        if let Some(reason) = state.completion_failure() {
            let level = Level::Warning;
            prompt = prompt.title_bottom(Line::styled(
                format!(
                    " {} {} ",
                    theme::icon(level),
                    clean(&reason)
                ),
                theme::level(level),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw(text.clone()),
                Span::styled(completion, theme::dim()),
            ]))
            .block(prompt),
            areas[2],
        );
        let column = Line::raw(text).width() as u16;
        if column + 2 < areas[2].width {
            frame.set_cursor_position((areas[2].x + 1 + column, areas[2].y + 1));
        }
    }
    let block = Block::bordered()
        .border_style(theme::border(workspace))
        .title(title(state))
        .title_alignment(Alignment::Center);
    let detail: Option<Vec<Line<'static>>> = if state.show_operation {
        Some(operation_lines(state))
    } else {
        state.detail.as_deref().map(crate::tui_detail::lines)
    };
    if state.help {
        let columns = crate::tui_keys::help(workspace, areas[3].width);
        let inner = block.inner(areas[3]);
        frame.render_widget(block, areas[3]);
        let parts = Layout::horizontal(vec![Constraint::Fill(1); columns.len()])
            .spacing(2)
            .split(inner);
        for (lines, part) in columns.into_iter().zip(parts.iter()) {
            frame.render_widget(
                Paragraph::new(lines)
                    .wrap(Wrap { trim: false })
                    .scroll((state.scroll, 0)),
                *part,
            );
        }
    } else if let Some(detail) = detail {
        frame.render_widget(
            Paragraph::new(detail)
                .scroll((state.scroll, 0))
                .wrap(Wrap { trim: false })
                .block(block),
            areas[3],
        );
    } else if state.native.is_some() {
        crate::resource_table::draw(frame, areas[3], state, block);
    } else {
        let stale = state.showing_stale_rows();
        let rows: Vec<_> = state
            .rows()
            .into_iter()
            .map(|row| {
                let style = if stale { theme::dim() } else { theme::tone(label_tone(row)) };
                ListItem::new(label(row)).style(style)
            })
            .collect();
        frame.render_stateful_widget(
            List::new(rows)
                .block(block)
                .highlight_style(theme::badge(workspace))
                .highlight_symbol("> "),
            areas[3],
            &mut ListState::default().with_selected(state.selected),
        );
    }
    frame.render_widget(Paragraph::new(footer_hints), areas[4]);
    let crumbs = Line::from(theme::crumbs(&crumbs(state), workspace));
    let bottom = Layout::horizontal([Constraint::Length(crumbs.width() as u16), Constraint::Min(0)])
        .split(areas[5]);
    frame.render_widget(Paragraph::new(crumbs), bottom[0]);
    frame.render_widget(
        Paragraph::new(Line::styled(state.refresh.label(), theme::dim()).right_aligned()),
        bottom[1],
    );
    frame.render_widget(Paragraph::new(message), areas[6]);
}

/// How the status of the latest change reads: running, done, or failed.
pub(crate) fn operation_level(status: &str) -> Level {
    if status.contains("in progress") || status.starts_with("Cancelling") {
        Level::Warning
    } else if status == "Operation completed" {
        Level::Info
    } else {
        Level::Error
    }
}

/// The operation log: the last failure as it was received, the failed
/// lookup of the cluster's kinds with kubectl's whole stderr, the status of
/// the latest change and its output, and the targets of changes whose
/// outcome is unknown.
fn operation_lines(state: &State) -> Vec<Line<'static>> {
    let raw = |text: &str| -> Vec<Line<'static>> {
        clean(text).lines().map(|line| Line::raw(line.to_owned())).collect()
    };
    let mut lines = Vec::new();
    if let Some(error) = &state.last_error {
        // The whole summary first, since the message area may have cut it,
        // then the failure as it was received.
        let which = if state.message_is_failure { "Last" } else { "Earlier" };
        lines.push(Line::styled(
            format!("{which} error ({})", clean(&error.code)),
            theme::level(Level::Error),
        ));
        let summary = crate::tui_failure::summarize(error);
        lines.push(Line::raw(clean(&summary.title)));
        if let Some(hint) = summary.hint {
            lines.push(Line::styled(hint, theme::dim()));
        }
        lines.extend(raw(&error.message));
        lines.push(Line::raw(""));
    }
    let target = crate::cluster_kinds::Target::of(&state.request);
    if let Some(failure) = state.cluster_kinds.failure(&target) {
        lines.push(Line::styled(
            format!(
                "Kinds lookup failed ({}); {}",
                clean(&failure.code),
                state.cluster_kinds.consequence(&target)
            ),
            theme::level(Level::Warning),
        ));
        lines.extend(raw(&failure.message));
        lines.push(Line::raw(""));
    }
    lines.push(Line::styled(
        clean(&state.operation_status),
        theme::level(operation_level(&state.operation_status)),
    ));
    lines.extend(raw(&state.operation_log));
    lines.extend(crate::tui_detail::lines(
        &serde_json::to_string_pretty(&state.uncertain).unwrap(),
    ));
    lines
}

/// The state that a row of a Hamn profile or environment reports.
fn label_tone(row: &Value) -> theme::Tone {
    if row["configurationError"].is_string() || row["configurationError"] == true
        || row["workspaceStatus"] == "unverified"
        || row["resources"]["errors"].as_object().is_some_and(|errors| !errors.is_empty())
        || row["dockerStatus"] == "recoveryRequired"
        || guest_disk_damaged(row)
        || guest_kernel_panic(row).is_some_and(|panic| panic.panicked)
    {
        return theme::Tone::Failed;
    }
    if row["disabled"] == true {
        return theme::Tone::Done;
    }
    match row["state"].as_str().or_else(|| row["State"].as_str()).unwrap_or("") {
        _ if service_failure(row).is_some() => theme::Tone::Failed,
        "stopped" | "asleep" | "exited" | "not created" => theme::Tone::Done,
        "starting" | "stopping" | "created" | "paused" | "restarting" => theme::Tone::Pending,
        _ => theme::Tone::Normal,
    }
}

pub fn draw_choice(frame: &mut Frame, selected: usize, settings: bool, error: &str) {
    let found = |name: &str| {
        if crate::native::spawn_finds(name) {
            Span::styled("found", theme::level(Level::Info))
        } else {
            Span::styled("missing", theme::level(Level::Error))
        }
    };
    let option = |index: usize, workspace: Workspace, name: &'static str, about: &'static str| {
        let chosen = index == selected;
        Line::from(vec![
            Span::raw(if chosen { "> " } else { "  " }),
            Span::styled(
                format!(" {} {name} ", index + 1),
                if chosen { theme::badge(workspace) } else { theme::value() },
            ),
            Span::raw(format!(" — {about}")),
        ])
    };
    let workspace = if selected == 0 { Workspace::Containers } else { Workspace::Kubernetes };
    let mut lines = vec![
        Line::styled(
            if settings {
                "Choose the workspace to open by default"
            } else {
                "Choose your default workspace"
            },
            theme::value(),
        ),
        Line::raw(""),
        option(0, Workspace::Containers, "Containers", "Docker containers, images, volumes and networks"),
        option(1, Workspace::Kubernetes, "Kubernetes", "resources in your kubeconfig context"),
        Line::raw(""),
        Line::from(vec![
            Span::styled("<1>/<2>", theme::key(workspace)),
            Span::raw(" or arrows to select, "),
            Span::styled("<Enter>", theme::key(workspace)),
            Span::raw(" to save"),
        ]),
        Line::from(if settings {
            vec![Span::styled("<Esc>", theme::key(workspace)), Span::raw(" returns without changing the default")]
        } else {
            vec![Span::styled("<q>", theme::key(workspace)), Span::raw(" exits")]
        }),
        Line::raw(""),
    ];
    lines.extend(
        clean(error)
            .lines()
            .map(|line| Line::styled(line.to_owned(), theme::level(Level::Error))),
    );
    lines.extend([
        Line::raw(""),
        Line::from(vec![
            Span::styled("Docker CLI: ", theme::label()),
            found("docker"),
            Span::styled(" | ", theme::dim()),
            Span::styled("kubectl: ", theme::label()),
            found("kubectl"),
        ]),
        Line::raw(match CURRENT {
            Platform::MacVm => "Containers: install Docker CLI, then e selects a Docker context or Hamn profile.",
            Platform::LinuxHost => "Containers: install Docker CLI, then e selects a Docker context.",
            Platform::Wsl => "Containers: e selects a Docker context. Use v for services and WSL distributions.",
        }),
        Line::raw("Kubernetes: install kubectl and configure kubeconfig; e selects an external cluster."),
        Line::styled("Connection and credentials are checked by the first resource query.", theme::dim()),
    ]);
    frame.render_widget(
        Paragraph::new(lines).wrap(Wrap { trim: false }).block(
            Block::bordered()
                .border_style(theme::border(workspace))
                .title(Line::styled(" Hamn settings ", theme::key(workspace))),
        ),
        frame.area(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    mod platform {
        use super::*;
        use serde_json::json;

        #[test]
        fn switching_structured_contexts_discards_the_previous_docker_browser() {
            let mut state = State::new(Request::default());
            state.request.profile = None;
            state.docker_context = Some("old".into());
            state.native = Some(crate::native::parse("ps", &state).unwrap());
            state.save_browser();
            state.view("vm").unwrap();
            state.view("docker containers list --context new").unwrap();
            state.save_browser();
            state.view("vm").unwrap();
            state.return_to_browser();
            assert_eq!(state.native.unwrap().args, ["--context", "new", "ps"]);
        }

        #[test]
        fn distribution_rows_show_wsl_version_and_availability_without_vm_resources() {
            let row = json!({"platform":"windows-wsl","name":"Legacy","state":"stopped",
                "wslVersion":1,"default":true,"targetable":false});
            let summary = label(&row);
            let detail = row_detail_text("vm list", &row);
            for text in [summary, detail] {
                for fact in ["Legacy", "WSL 1", "stopped", "unavailable"] {
                    assert!(text.contains(fact), "{text}");
                }
                assert!(!text.contains("Profile") && !text.contains("Disk") && !text.contains("CPU"));
            }
        }

        #[cfg(not(target_os = "macos"))]
        #[test]
        fn structured_docker_actions_confirm_the_host_after_leaving_a_vm() {
            let mut state = State::new(Request::default());
            assert!(state.request.profile.is_none() && !state.hamn_environment());
            assert_eq!(state.view("vm configure").unwrap_err().code, "unsupportedOnPlatform");
            state.request.profile = Some("Debian".into());
            assert!(state.view("containers").unwrap().profile.is_none());
            state.accept(Ok(json!([{"Id":"alpha","State":"running"}])));
            let stop = state.action("stop").unwrap();
            assert!(stop.host_engine && stop.profile.is_none() && stop.context.is_none());
            assert!(confirmation(&stop, 100).join("\n").contains("Host Docker Engine"));
            state.view("docker containers list --context remote").unwrap();
            state.accept(Ok(json!([{"Id":"alpha","State":"running"}])));
            let stop = state.action("stop").unwrap();
            assert!(!stop.host_engine && stop.context.as_deref() == Some("remote"));
        }

        #[cfg(windows)]
        #[test]
        fn picker_opens_the_selected_distribution_and_keeps_docker_separate() {
            use crate::tui_keys::hints;
            let mut state = State::new(Request::default());
            state.docker_context = Some("work".into());
            state.native = Some(crate::native::parse("ps", &state).unwrap());
            assert!(hints(&state).contains(&("v", "services, WSL")));
            state.open_picker();
            state.environment_picker = true;
            let old = json!({"platform":"windows-wsl","name":"Legacy","wslVersion":1,"targetable":false});
            let distro = json!({"platform":"windows-wsl","name":"Debian","state":"running",
                "wslVersion":2,"default":false,"targetable":true});
            state.accept(Ok(json!([old, distro, {"environmentKind":"docker","name":"Debian"}])));
            state.selected = Some(1);
            let list = state.open_distribution(&distro).unwrap();
            assert_eq!(list.operation(), "vm list");
            assert!(list.context.is_none() && state.native.is_none());
            state.accept(Ok(json!([distro, old])));
            assert_eq!(state.action("stop").unwrap().profile.as_deref(), Some("Debian"));
            assert_eq!(state.action("delete").unwrap_err().code, "unsupportedOnPlatform");
            let screen = rendered(&state, 160, 32).join("\n");
            assert!(screen.contains("WSL 2") && screen.contains("Debian") && screen.contains("<t> stop"), "{screen}");
            assert!(!screen.contains("reset disk") && !screen.contains("settings") && !screen.contains("purge"));
            state.selected = Some(1);
            assert!(!hints(&state).iter().any(|(key, _)| matches!(*key, "s" | "t")));
            // A service and a distribution that has its name: only the first has
            // actions, and a refresh in another order keeps the selected one.
            let service = json!({"kind": "Service", "name": "Debian", "state": "asleep"});
            let hidden = json!({"platform": "windows-wsl", "name": "Debian", "state": "running", "wslVersion": 2,
                "default": false, "targetable": false, "reason": "wsl --terminate Debian"});
            state.accept(Ok(json!([service, hidden])));
            state.selected = Some(0);
            assert!(state.action("stop").unwrap().service && state.purge().is_ok());
            state.accept(Ok(json!([hidden, service])));
            assert!(is_service(&state.selected().unwrap()));
            state.selected = Some(0);
            for action in ["start", "stop", "delete", "reset", "logs"] {
                assert_eq!(state.action(action).unwrap_err().code, "unsupportedOnPlatform", "{action}");
            }
            assert!(!hints(&state).iter().any(|(key, _)| matches!(*key, "s" | "t")));
            state.return_to_browser();
            assert_eq!(state.native.unwrap().args, ["--context", "work", "ps"]);
            assert!(state.request.profile.is_none());
        }

        /// A row of `vm list` where a service is a container.
        fn container_row(name: &str, changes: Value) -> Value {
            let mut row = json!({"kind": "Service", "name": name, "state": "asleep", "reason": null,
                "directory": format!("/home/me/.hamn/{name}"), "address": "127.0.0.1:20080", "protocol": "http", "port": 80,
                "image": {"profile": "default", "reference": "nginx:1.27", "id": "sha256:00"}, "cpus": 8, "memoryMiB": 256,
                "rootGiB": 4, "idleSeconds": 60, "atLogin": true, "data": null, "connects": [],
                "openConnections": null, "lastActivityMs": null, "readySinceMs": null,
                "engine": {"place": "/var/run/docker.sock", "sameKernel": true}, "openedBy": "systemd",
                "notApplied": [{"setting": "rootGiB", "applied": null}], "rootDiskLostMs": null,
                "wake": {"admitted": null, "reasons": [], "error": "notChecked"}, "lastResult": null});
            for (key, value) in changes.as_object().unwrap() {
                row[key] = value.clone();
            }
            row
        }

        #[test]
        fn a_container_row_says_why_it_is_closed_before_anything_else() {
            let asleep = container_row("web", json!({}));
            assert_eq!(label(&asleep), "web  Service  asleep  127.0.0.1:20080  nginx:1.27");
            let closed = container_row("web", json!({"state": "closed",
                "reason": "systemd closed the address:\x1b[31m\nresources; vm start opens it again",
                "lastResult": {"result": "failed", "message": "waited for port 80"}}));
            assert_eq!(label(&closed), "web  Service  closed  127.0.0.1:20080  nginx:1.27  systemd closed the address: [31m resources; \
                vm start opens it again  last start failed: waited for port 80");
            let detail = service_detail(&closed, &[]);
            assert!(detail.contains("\nState: closed, systemd closed the address:"), "{detail}");
            assert!(!detail.lines().any(|line| line.starts_with("resources")), "{detail}");
            // Not looked at is neither a refusal nor a damaged record.
            assert!(!detail.contains("unreadable") && !detail.contains("refused"), "{detail}");
            let refused = container_row("web", json!({"wake": {"admitted": false, "reasons": ["memory"]}}));
            assert!(label(&refused).ends_with("nginx:1.27  wake refused now: memory"), "{}", label(&refused));
        }

        #[test]
        fn a_container_detail_names_its_engine_and_what_that_does_not_apply() {
            let row = container_row("web", json!({
                "data": {"mountPoint": "/data", "sizeGiB": 5, "path": "hamn.00ff.web.data"}, "openedBy": "resident",
                "notApplied": [{"setting": "rootGiB", "applied": null}, {"setting": "data.sizeGiB", "applied": null},
                    {"setting": "cpus", "applied": "4"}, {"setting": "swap", "applied": null}],
                "rootDiskLostMs": 1797900000000u64, "wake": {"admitted": true, "reasons": []},
                "recordError": "service-engine.json: line 1\nState: running"}));
            let detail = service_detail(&row, &[]);
            for line in ["Docker Engine: /var/run/docker.sock", "CPU: 8 (4 applied)", "Memory: 256 MiB and swap",
                "Root disk: 4 GiB (not applied)", "Data volume: 5 GiB (not applied) at /data, hamn.00ff.web.data",
                "Wake: this computer has room for it now", "Files outside the data volume lost at: 2026-12-22T00:40:00Z",
                "Records: cannot be read: service-engine.json: line 1 State: running",
                "Address held by: hamn service-host; when it ends, no service wakes until the next vm start"] {
                assert!(detail.lines().any(|shown| shown == line), "{line}: {detail}");
            }
            assert!(!detail.contains("Mac") && !detail.contains("null") && !detail.contains("Docker of profile"), "{detail}");
            for state in ["closed", "stopped"] {
                let closed = service_detail(&container_row("web", json!({"state": state})), &[]);
                assert!(!closed.contains("held by"), "{closed}");
            }
            // Nothing is known of an engine before the first record.
            let bare = service_detail(&container_row("web", json!({"engine": null, "openedBy": null, "notApplied": [],
                "left": {"containers": [], "error": "notChecked"}})), &[]);
            assert!(bare.contains("\nStill running: not checked, its Docker Engine is not known"), "{bare}");
            assert!(bare.contains("\nDocker Engine: -\n") && !bare.contains("Mac") && !bare.contains("held by"), "{bare}");
        }

        #[cfg(target_os = "linux")]
        mod services {
            use super::*;
            use crate::tui_keys::{RowKey, hints, row_key};
            use crossterm::event::{KeyCode, KeyModifiers};

            /// `v` in the Docker browser, answered with `rows`.
            fn panel(rows: Value) -> State {
                let mut state = State::new(Request::default());
                state.native = Some(crate::native::parse("ps", &state).unwrap());
                assert!(state.offers_vm_panel() && hints(&state).contains(&("v", "services")));
                state.save_browser();
                state.native = None;
                state.view("vm").unwrap();
                state.accept(Ok(rows));
                state
            }

            #[test]
            fn list_detail_and_logs_fit_80_by_24() {
                let mut state = panel(json!([
                    container_row("db", json!({"state": "running", "openConnections": 1, "wake": null})),
                    container_row("web", json!({"state": "closed", "reason": "the address is closed; vm start opens it again"})),
                ]));
                let list = rendered(&state, 80, 24).join("\n");
                for shown in ["vm list[2]", "db  Service  running  127.0.0.1:20080  nginx:1.27  1 connection",
                    "web  Service  closed  127.0.0.1:20080  nginx:1.27  the address is closed",
                    "<Enter> detail", "<s> start", "<t> stop", "<l> logs", "<Esc> containers"] {
                    assert!(list.contains(shown), "{shown}: {list}");
                }
                assert!(!list.contains("VM") && !list.contains("disk"), "{list}");
                state.move_by(1);
                assert!(state.enter().unwrap().is_none());
                let detail = rendered(&state, 80, 24).join("\n");
                for shown in ["Service web", "State: closed, the address is closed; vm start opens it again",
                    "Address: 127.0.0.1:20080", "<Esc> back", "<l> logs", "<s> start"] {
                    assert!(detail.contains(shown), "{shown}: {detail}");
                }
                let lines: Vec<_> = (0..200).map(|line| format!("line {line}")).collect();
                state.accept(Ok(json!({"profile": "web", "lines": lines, "truncated": true})));
                let logs = rendered(&state, 80, 24).join("\n");
                assert!(logs.contains("line 199") && logs.contains("<Esc> back"), "{logs}");
            }

            #[test]
            fn the_keys_of_a_service_act_on_it_and_no_others_do() {
                let mut state = panel(json!([container_row("web", json!({}))]));
                let press = |state: &State, key: char, modifiers| row_key(state, KeyCode::Char(key), modifiers);
                for (key, action) in [('s', "start"), ('t', "stop"), ('l', "logs")] {
                    assert_eq!(press(&state, key, KeyModifiers::NONE), Some(RowKey::Hamn(action)));
                    assert_eq!(state.action(action).unwrap().profile.as_deref(), Some("web"));
                }
                assert_eq!(press(&state, 'd', KeyModifiers::CONTROL), Some(RowKey::Hamn("delete")));
                assert_eq!(press(&state, 'd', KeyModifiers::NONE), Some(RowKey::Detail));
                for key in ['r', 'g', 'y', 'F'] {
                    assert_eq!(press(&state, key, KeyModifiers::NONE), None, "{key}");
                }
                for (key, label) in [("x", "new container"), ("X", "purge"), ("Ctrl+D", "delete")] {
                    assert!(hints(&state).contains(&(key, label)), "{key}: {:?}", hints(&state));
                }
                assert!(!hints(&state).iter().any(|(key, _)| ["A", "c", "r", "g"].contains(key)), "{:?}", hints(&state));
                for (request, impact) in [
                    (state.action("start"), "wait until it answers"),
                    (state.action("stop"), "Its container, data volume and settings are kept"),
                    (state.action("delete"), "Its data volume and settings are kept"),
                    (state.action("reset"), "every file written outside the data volume is lost"),
                    (state.purge(), "data volume with everything on it"),
                ] {
                    let request = request.unwrap();
                    let text = confirmation(&request, 400).join("\n");
                    assert!(text.contains("Service: \"web\"") && text.contains(impact), "{text}");
                    assert!(!text.contains("VM") && !text.contains("Profile"), "{text}");
                    assert!(confirmation_visible(&request, ratatui::layout::Rect::new(0, 0, 80, 24)), "{text}");
                }
                // An empty list has nothing for them to act on.
                state.accept(Ok(json!([])));
                for key in ['s', 't', 'l'] {
                    assert_eq!(press(&state, key, KeyModifiers::NONE), None, "{key}");
                }
                assert!(state.purge().is_err() && state.action("reset").is_err());
            }

            /// The name of a service is no target of the Docker CLI, and what is
            /// typed there reaches the engine that was shown before.
            #[test]
            fn leaving_the_services_returns_to_the_same_engine() {
                for context in [None, Some("remote".to_owned())] {
                    let mut state = State::new(Request::default());
                    state.docker_context = context;
                    state.native = Some(crate::native::parse("ps", &state).unwrap());
                    let before = state.native.clone().unwrap().args;
                    state.save_browser();
                    state.native = None;
                    state.view("vm").unwrap();
                    state.accept(Ok(json!([container_row("web", json!({}))])));
                    state.enter().unwrap();
                    assert_eq!(state.request.profile.as_deref(), Some("web"));
                    state.return_to_browser();
                    assert!(state.request.profile.is_none() && !state.vm_panel());
                    assert_eq!(state.native.unwrap().args, before);
                }
            }

            /// Enter in the panel leaves the service's name in the request. A
            /// Docker query that is typed after that comes back all the same.
            #[test]
            fn a_query_typed_after_a_service_was_opened_comes_back_from_the_panel() {
                let mut state = panel(json!([container_row("web", json!({}))]));
                state.enter().unwrap();
                state.native = Some(crate::native::parse("ps --filter label=app", &state).unwrap());
                let typed = state.native.clone().unwrap().args;
                state.accept(Ok(json!([{"ID": "a"}, {"ID": "b"}])));
                state.detail = None;
                state.selected = Some(1);
                state.save_browser();
                state.native = None;
                state.view("vm").unwrap();
                state.return_to_browser();
                assert_eq!(state.native.unwrap().args, typed);
                assert_eq!(state.selected, Some(1));
                assert!(state.request.profile.is_none());
            }

            #[test]
            fn logs_of_the_selected_row_carry_its_name() {
                let mut state = panel(json!([container_row("db", json!({})), container_row("web", json!({}))]));
                // The one that Enter opened before is not the one selected now.
                state.request.profile = Some("db".into());
                state.move_by(1);
                assert_eq!(state.action("logs").unwrap().profile.as_deref(), Some("web"));
                state.accept(Ok(json!({"profile": "web", "lines": ["ready"], "truncated": false})));
                let screen = rendered(&state, 80, 24).join("\n");
                assert!(screen.contains(" Service web ") && screen.contains("ready"), "{screen}");
            }

            #[test]
            fn typed_reads_name_their_service_and_can_be_scrolled() {
                let mut state = State::new(Request::default());
                state.native = Some(crate::native::parse("ps", &state).unwrap());
                let before = state.native.clone().unwrap().args;
                let logs: Vec<String> = (0..60).map(|line| format!("line {line}")).collect();
                for (command, answer, shown) in [
                    ("vm status --profile web", container_row("web", json!({})), "\"address\": \"127.0.0.1:20080\""),
                    ("vm logs --profile web", json!({"profile": "web", "lines": logs, "truncated": false}), "line 59"),
                ] {
                    state.save_browser();
                    let request = state.view(command).unwrap();
                    assert!(request.profile.as_deref() == Some("web") && !request.mutates());
                    state.accept(Ok(answer));
                    let screen = rendered(&state, 80, 24).join("\n");
                    for text in ["Environment: services", "Service web", shown, "<Esc> containers", "<j/k> scroll"] {
                        assert!(screen.contains(text), "{text}: {screen}");
                    }
                    let first = state.scroll;
                    state.move_by(1);
                    assert_eq!(state.scroll, first + 1);
                    state.return_to_browser();
                    assert_eq!(state.native.as_ref().unwrap().args, before);
                }
            }

            #[test]
            fn a_typed_apply_says_what_it_does_to_the_service_before_it_runs() {
                let mut state = panel(json!([]));
                for (command, impact) in [
                    ("vm apply --profile web --file web.yaml", "every file written outside the data volume is lost"),
                    ("vm apply --profile web --file web.yaml --start", "Starts the service: yes"),
                ] {
                    let request = state.view(command).unwrap();
                    assert!(request.mutates());
                    let text = confirmation(&request, 400).join("\n");
                    for shown in ["Confirm vm apply", "Service: \"web\"", "Definition file: \"web.yaml\"", impact] {
                        assert!(text.contains(shown), "{shown}: {text}");
                    }
                    assert!(!text.contains("VM") && !text.contains("disk"), "{text}");
                    assert!(confirmation_visible(&request, ratatui::layout::Rect::new(0, 0, 80, 24)), "{text}");
                }
            }

            #[test]
            fn a_service_with_an_unreadable_definition_can_be_stopped() {
                let mut state = panel(json!([{"kind": "Service", "name": "bad", "state": "unknown",
                    "directory": "/home/me/.hamn/bad", "configurationError": "cpus is required"}]));
                assert_eq!(state.action("stop").unwrap().profile.as_deref(), Some("bad"));
                state.enter().unwrap();
                let detail = state.detail.take().unwrap();
                for text in ["Service: bad\nState: unknown", "cannot be read: cpus is required", "t stops the service", "data volume"] {
                    assert!(detail.contains(text), "{text}: {detail}");
                }
                assert!(!detail.contains("VM") && !detail.contains("null"), "{detail}");
            }

            #[test]
            fn without_a_service_the_list_says_what_it_said() {
                let state = panel(json!([]));
                let screen = rendered(&state, 80, 24).join("\n");
                assert!(screen.contains("Environment: Hamn manages no VM on Linux") && screen.contains("vm list[0]"), "{screen}");
                assert_eq!(hints(&state), [("Esc", "containers"), (":", "command"), ("?", "help"), ("q", "quit")]);
            }
        }
    }

    #[test]
    fn vm_access_identifies_networks_without_a_name_by_id() {
        let row = serde_json::json!({
            "resources": {"networks": [
                {"name":null, "id":"network-a"},
                {"name":"", "id":"network-b"},
                {"name":"bridge", "id":"network-c"}
            ]}
        });
        let detail = access_detail(&row);
        assert!(detail.ends_with("Networks: 3\n  network-a\n  network-b\n  bridge"), "{detail}");
    }

    #[test]
    fn vm_access_rows_and_details_escape_controls_in_reported_fields() {
        let row = serde_json::json!({
            "name":"work", "workspaceStatus":"verified", "workspace":"/repo\nVM: fake",
            "state":"running\nProfile: fake", "dockerSocket":"/path\tto/socket",
            "sharedDirectories":[{"hostPath":"/repo", "guestPath":"/work\nnot-a-field", "writable":false}],
            "resources":{"containers":[{"names":["/web\r\nStatus: fake"]}]}
        });
        assert_eq!(access_label(&row).lines().count(), 2);
        let detail = access_detail(&row);
        for escaped in [r"/repo\nVM: fake", r"running\nProfile: fake", r"/path\tto/socket",
                        r"/work\nnot-a-field", r"/web\r\nStatus: fake"] {
            assert!(detail.contains(escaped), "{escaped}: {detail}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vm_access_filters_profiles_and_follows_the_selected_workspaces_resources() {
        use serde_json::json;
        let mut state = State::new(Request::default());
        state.accept(Ok(json!([{"Id":"original", "State":"running"}])));
        let request = state.view("vm access").unwrap();
        assert!(!request.mutates() && request.profile.is_none() && request.workspace.is_none());
        let mut rows = json!([
            {"name":"ws-1", "state":"running", "workspace":"/repo/tree", "workspaceStatus":"verified",
             "cpus":3, "memoryMiB":2048, "diskGiB":40, "dockerStatus":"ready",
             "dockerSocket":"/vm/docker.sock", "sharedDirectories":[
                 {"hostPath":"/repo/tree", "guestPath":"/work", "writable":true},
                 {"hostPath":"/repo/.git", "guestPath":"/git", "writable":false}
             ], "resources":{"containers":[{"names":["/web"], "state":"running", "image":"app:v1"}],
                 "images":[{"tags":[], "id":"untagged-id"}], "networks":[{"name":"bridge"}],
                 "volumes":null, "errors":{"volumes":"permissionDenied"}}},
            {"name":"old", "state":"stopped", "workspace":"/gone", "workspaceStatus":"unverified",
             "configurationError":true}
        ]);
        state.accept(Ok(rows.clone()));
        let screen = rendered(&state, 100, 28).join("\n");
        for marker in ["vm access[2]", "ws-1  /repo/tree", "3 CPU  2048 MiB  40 GiB disk",
                       "old  unverified  /gone", "unreadable configuration"] {
            assert!(screen.contains(marker), "{marker}: {screen}");
        }
        state.input = Some(('/', String::new()));
        state.edit_input("tree", false);
        state.close_input();
        assert_eq!(state.rows().len(), 1);
        assert!(state.enter().unwrap().is_none());
        let detail = state.detail.as_deref().unwrap();
        for marker in ["read/write  /repo/tree → /work", "read-only  /repo/.git → /git",
                       "/web  running  app:v1", "untagged-id", "bridge", "volumes query failed: permissionDenied"] {
            assert!(detail.contains(marker), "{marker}: {detail}");
        }
        assert_eq!(state.action("delete").unwrap_err().code, "readOnly");
        assert_eq!(state.view_request().operation(), "vm access");
        assert!(state.may_refresh_in_background());
        rows[0]["resources"] = Value::Null;
        rows[0]["dockerStatus"] = "unavailable".into();
        state.accept(Ok(rows));
        assert!(state.detail.as_deref().unwrap().contains("Docker resources: not queried"));
        assert!(state.cancel_picker());
        assert_eq!(state.selected().unwrap()["Id"], "original");
        assert_eq!(state.view_request().operation(), "docker containers list");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn vm_access_filter_never_retargets_a_following_command() {
        let mut state = State::new(Request::default());
        state.view("vm access --workspace .").unwrap();
        assert!(state.view("vm access --workspace . --profile bad").is_err());
        assert_eq!(state.view_request().workspace.as_deref(), Some("."));
        state.view("vm access --profile other").unwrap();
        assert_eq!(state.view_request().profile.as_deref(), Some("other"));
        assert_eq!(state.view("vm stop").unwrap().profile.as_deref(), Some("default"));
        assert_eq!(state.view("containers").unwrap().profile.as_deref(), Some("default"));
        assert!(!state.cancel_picker());
        assert_eq!(state.view_request().operation(), "docker containers list");
    }

    #[test]
    fn structured_target_switches_keep_header_scope_and_followup_requests_consistent() {
        let mut state = State::new(Request::default());
        let remote = state
            .view("docker containers list --context remote --docker-config /fixture/config")
            .unwrap();
        assert!(remote.profile.is_none());
        assert_eq!(state.docker_context.as_deref(), Some("remote"));
        assert_eq!(state.docker_config.as_deref(), Some("/fixture/config"));
        assert!(!state.hamn_environment());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 32)).unwrap();
        terminal.draw(|frame| draw(frame, &state)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Docker context remote"));
        assert!(!rendered.contains("<v> VM settings"));
        let inherited = state.view("docker containers list").unwrap();
        assert_eq!(inherited.context, remote.context);
        assert_eq!(inherited.docker_config, remote.docker_config);
        let native = crate::native::parse("ps", &state).unwrap();
        assert!(
            native
                .args
                .windows(2)
                .any(|args| args == ["--context", "remote"])
        );
        assert!(
            native
                .args
                .windows(2)
                .any(|args| args == ["--config", "/fixture/config"])
        );
        for command in [
            "docker containers list --context remote --profile local",
            "docker containers list --context ''",
            "docker containers list --profile invalid:name",
        ] {
            assert!(state.view(command).is_err());
            assert_eq!(state.docker_context.as_deref(), Some("remote"));
            assert_eq!(state.docker_config.as_deref(), Some("/fixture/config"));
            assert_eq!(state.request.context.as_deref(), Some("remote"));
        }
        let local = state
            .view("docker containers list --profile local")
            .unwrap();
        assert_eq!(local.profile.as_deref(), Some("local"));
        assert!(state.docker_context.is_none() && state.docker_config.is_none());
        assert!(state.hamn_environment());
        terminal.draw(|frame| draw(frame, &state)).unwrap();
        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(rendered.contains("Hamn profile local"));
        assert!(rendered.contains("<v> VM settings"));
        let inherited = state.view("docker containers list").unwrap();
        assert_eq!(inherited.profile.as_deref(), Some("local"));
        assert!(inherited.context.is_none());
        assert!(
            state
                .view("docker containers list --context remote --profile local")
                .is_err()
        );
        assert_eq!(state.request.profile.as_deref(), Some("local"));
        assert!(state.docker_context.is_none());
    }
    #[test]
    fn structured_docker_views_inherit_only_the_docker_target_and_config() {
        let mut state = State::new(Request {
            context: Some("kube-only".into()),
            ..Default::default()
        });
        let request = state.view("docker containers list").unwrap();
        assert_eq!(request.profile.as_deref(), Some("default"));
        assert!(request.context.is_none());
        state.docker_context = Some("docker-context".into());
        state.docker_config = Some("/fixture/docker-config".into());
        let request = state.view("docker containers list").unwrap();
        assert!(request.profile.is_none());
        assert_eq!(request.context.as_deref(), Some("docker-context"));
        assert_eq!(
            request.docker_config.as_deref(),
            Some("/fixture/docker-config")
        );
        let request = state.view("docker containers list --profile own").unwrap();
        assert_eq!(request.profile.as_deref(), Some("own"));
        assert!(request.context.is_none());
        assert!(request.docker_config.is_none());
    }
    #[test]
    fn refresh_keeps_identity_and_never_selects_a_replacement_or_ambiguous_row() {
        let mut state = State::new(Request::default());
        state.native = Some(crate::native::parse("ps", &state).unwrap());
        let a = serde_json::json!({"ID":"a", "Names":"alpha"});
        let b = serde_json::json!({"ID":"b", "Names":"beta"});
        let c = serde_json::json!({"ID":"c", "Names":"gamma"});
        state.accept(Ok(serde_json::json!([a, b, c])));
        state.move_by(1);
        state.accept(Ok(serde_json::json!([c, a, b])));
        assert_eq!(state.selected().unwrap()["ID"], "b");
        state.accept(Ok(serde_json::json!([a, c])));
        assert!(state.selected().is_none());
        state.accept(Ok(serde_json::json!([b, a, c])));
        assert!(
            state.selected().is_none(),
            "automatic refresh cannot reselect"
        );
        state.move_by(1);
        assert_eq!(state.selected().unwrap()["ID"], "b");
        state.accept(Ok(serde_json::json!([b, b])));
        assert!(
            state.selected().is_none(),
            "ambiguous identity must clear selection"
        );
    }
    #[test]
    fn kubernetes_selection_distinguishes_namespace_uid_and_ignores_resource_version() {
        let mut state = State::new(Request::default());
        state.workspace = Workspace::Kubernetes;
        let pod = |ns: &str, uid: &str, version: &str| serde_json::json!({"metadata":{"name":"same", "namespace":ns,"uid":uid,"resourceVersion":version}});
        state.accept(Ok(serde_json::json!([
            pod("a", "a", "1"),
            pod("b", "b", "1")
        ])));
        state.move_by(1);
        state.accept(Ok(serde_json::json!([
            pod("b", "b", "2"),
            pod("a", "a", "1")
        ])));
        assert_eq!(state.selected().unwrap()["metadata"]["namespace"], "b");
        state.accept(Ok(serde_json::json!([
            pod("b", "replacement", "3"),
            pod("a", "a", "1")
        ])));
        assert!(state.selected().is_none());
    }
    #[test]
    fn paste_and_typing_share_filter_updates_and_command_paste_does_not_filter() {
        let mut state = State::new(Request::default());
        state.native = Some(crate::native::parse("ps", &state).unwrap());
        state.accept(Ok(
            serde_json::json!([{"ID":"a","Names":"alpha"},{"ID":"b","Names":"beta"}]),
        ));
        state.move_by(1);
        state.input = Some(('/', String::new()));
        state.edit_input("beta", false);
        assert_eq!(state.rows().len(), 1);
        assert_eq!(state.selected().unwrap()["ID"], "b");
        state.clear_filter();
        assert_eq!(state.selected().unwrap()["ID"], "b");
        state.input = Some((':', String::new()));
        state.edit_input("get pods", false);
        assert!(state.filter.is_empty());
        state.input = Some(('/', String::new()));
        state.edit_input("missing", false);
        assert!(state.selected().is_none());
    }
    #[test]
    fn filtering_preserves_identity_and_clears_hidden_or_ambiguous_selection() {
        let mut state = State::new(Request::default());
        state.native = Some(crate::native::parse("ps", &state).unwrap());
        state.accept(Ok(
            serde_json::json!([{"ID":"a","Names":"alpha"},{"ID":"b","Names":"beta"}]),
        ));
        state.move_by(1);
        state.input = Some(('/', String::new()));
        state.edit_input("a", false);
        assert_eq!(state.selected().unwrap()["ID"], "b");
        state.edit_input("", true);
        assert_eq!(state.selected().unwrap()["ID"], "b");
        state.edit_input("alpha", false);
        assert_eq!(state.rows().len(), 1);
        assert!(state.selected().is_none());
        state.clear_filter();
        assert!(state.selected().is_none());
        state.move_by(1);
        state.accept(Ok(
            serde_json::json!([{"ID":"a","Names":"alpha"},{"ID":"a","Names":"alpha duplicate"}]),
        ));
        state.input = Some(('/', String::new()));
        state.edit_input("alpha", false);
        assert!(state.selected().is_none());
    }
    #[test]
    fn refresh_backoff_is_bounded_and_success_resets_it() {
        let mut refresh = Refresh::default();
        let now = std::time::Instant::now();
        refresh.complete(false, now);
        assert_eq!(refresh.next.duration_since(now).as_secs(), 4);
        for _ in 0..20 {
            refresh.complete(false, now);
        }
        assert_eq!(refresh.next.duration_since(now).as_secs(), 60);
        refresh.paused = true;
        assert!(!refresh.due(now + std::time::Duration::from_secs(100)));
        refresh.complete(true, now);
        assert_eq!(refresh.failures, 0);
        assert_eq!(refresh.next.duration_since(now).as_secs(), 2);
    }
    #[test]
    fn waiting_for_a_vm_polls_at_the_normal_interval_without_claiming_success() {
        let mut refresh = Refresh::default();
        let now = std::time::Instant::now();
        for _ in 0..3 {
            refresh.complete(false, now);
        }
        assert!(refresh.label().contains("retry backoff (3)"));
        refresh.wait(now);
        assert_eq!(refresh.failures, 0);
        assert_eq!(refresh.next.duration_since(now).as_secs(), 2);
        assert!(refresh.last_success.is_none());
        let label = refresh.label();
        assert!(
            label.contains("last OK never") && !label.contains("backoff"),
            "{label}"
        );
        refresh.paused = true;
        refresh.wait(now);
        assert!(!refresh.due(now + std::time::Duration::from_secs(100)));
    }
    #[test]
    fn last_success_label_keeps_a_fixed_width_across_refreshes() {
        let mut refresh = Refresh::default();
        for (time, shown) in [
            (
                "2026-09-30T05:12:33.123456789Z",
                "last OK 2026-09-30T05:12:33Z",
            ),
            ("2026-09-30T05:12:35.9Z", "last OK 2026-09-30T05:12:35Z"),
            ("2026-09-30T05:12:37Z", "last OK 2026-09-30T05:12:37Z"),
        ] {
            refresh.last_success = Some(time.parse().unwrap());
            let label = refresh.label();
            assert!(label.ends_with(shown), "{label}");
        }
    }
    #[cfg(target_os = "macos")]
    fn services(rows: Value) -> State {
        let mut state = State::new(Request::default());
        state.view("vm").unwrap();
        state.accept(Ok(rows));
        state
    }
    #[cfg(target_os = "macos")]
    fn service_row(name: &str, changes: Value) -> Value {
        let mut row = serde_json::json!({"kind": "Service", "name": name, "state": "asleep",
            "directory": format!("/Users/me/.hamn/{name}"), "address": "127.0.0.1:8080", "protocol": "http", "port": 80,
            "image": {"profile": "default", "reference": "nginx", "id": "sha256:00"}, "cpus": 1, "memoryMiB": 256,
            "rootGiB": 4, "idleSeconds": 60, "atLogin": true, "data": null, "connects": [],
            "openConnections": null, "lastActivityMs": null, "readySinceMs": null,
            "wake": {"admitted": true, "reasons": []}, "lastResult": null});
        for (key, value) in changes.as_object().unwrap() {
            row[key] = value.clone();
        }
        row
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_service_row_shows_one_line_whatever_the_guest_said() {
        let hostile = format!("waited\n> fake  Service  running\x1b[31m{}", "y".repeat(4096));
        let failed = service_row("web", serde_json::json!({"state": "stopped", "address": null,
            "wake": {"admitted": false, "reasons": ["memory", "battery"]},
            "lastResult": {"result": "failed", "reason": "notReady", "timeMs": 1797900000000u64,
                "message": hostile, "failures": 3}}));
        let text = label(&failed);
        assert!(!text.contains(['\n', '\x1b']), "{text:?}");
        assert!(text.starts_with("web  Service  stopped  services only  nginx  wake refused now: memory, battery  last start failed: waited > fake"), "{text}");
        assert_eq!(label_tone(&failed), theme::Tone::Failed);
        let detail = service_detail(&failed, &[]);
        assert!(!detail.contains('\x1b') && !detail.lines().any(|line| line.starts_with("> fake")), "{detail}");
        assert!(detail.contains("\nFailures in a row: 3") && detail.contains("Last result at: 2026-12-22T00:40:00Z"), "{detail}");
        assert!(detail.contains("\nAddress: none; only services connect to it"), "{detail}");

        let asleep = service_row("web", serde_json::json!({}));
        assert_eq!(label(&asleep), "web  Service  asleep  127.0.0.1:8080  nginx");
        assert_eq!(label_tone(&asleep), theme::Tone::Done);
        let running = service_row("web", serde_json::json!({"state": "running", "openConnections": 1, "wake": null,
            "image": {"profile": "default", "build": {"context": "./app"}, "id": "sha256:00"},
            "lastResult": {"result": "ready", "message": "answered on port 80"}}));
        assert_eq!(label(&running), "web  Service  running  127.0.0.1:8080  built from ./app  1 connection");
        assert_eq!(label_tone(&running), theme::Tone::Normal);
        // Records that cannot be read say so.
        let damaged = service_row("web", serde_json::json!({"wake": {"error": "limits"}, "lastResult": {"error": "a\nb"}}));
        assert_eq!(label(&damaged), "web  Service  asleep  127.0.0.1:8080  nginx  wake limits unreadable: limits  last result unreadable: a b");
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_service_detail_follows_its_row_and_its_neighbours() {
        let rows = |state: &str| serde_json::json!([
            service_row("db", serde_json::json!({"state": state})),
            service_row("web", serde_json::json!({"connects": ["db", "gone"],
                "data": {"mountPoint": "/data", "sizeGiB": 5, "path": "/Users/me/.hamn/web/data.img"}})),
        ]);
        let mut state = services(rows("asleep"));
        assert!(state.enter().unwrap().is_none());
        assert!(state.detail.as_ref().unwrap().contains("\nUsed by: web"), "{:?}", state.detail);
        state.move_by(1);
        state.detail = None;
        state.selected = Some(1);
        state.enter().unwrap();
        for fact in ["Connects to: db (asleep), gone (missing)", "Data disk: 5 GiB at /data, /Users/me/.hamn/web/data.img",
            "Sleeps: after 60 s without a connection", "At login: opens"] {
            assert!(state.detail.as_ref().unwrap().contains(fact), "{fact}: {:?}", state.detail);
        }
        state.accept(Ok(rows("running")));
        assert!(state.detail.as_ref().unwrap().contains("db (running)"), "{:?}", state.detail);
        // Leaving the panel never points the Docker view at the service.
        assert_eq!(state.request.profile.as_deref(), Some("web"));
        state.return_to_browser();
        assert_eq!(state.request.profile.as_deref(), Some("default"));
        assert_eq!(state.native.as_ref().and_then(|i| i.hamn_profile.as_deref()), Some("default"));
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_service_that_a_command_names_does_not_become_the_docker_environment() {
        for command in ["vm logs --profile web", "vm status --profile web"] {
            let mut state = State::new(Request { profile: Some("work".into()), ..Request::default() });
            state.native = Some(crate::native::parse("ps --filter label=kept", &state).unwrap());
            assert_eq!(state.view(command).unwrap().profile.as_deref(), Some("web"));
            // `dispatch` asks whether it is one.
            state.typed_service = Some("web".into());
            state.accept(Ok(serde_json::json!({"profile": "web", "lines": ["x"], "truncated": false})));
            assert!(rendered(&state, 120, 32).join("\n").contains("Profile web"));
            state.return_to_browser();
            assert_eq!(state.request.profile.as_deref(), Some("work"));
            let native = state.native.unwrap();
            assert!(native.hamn_profile.as_deref() == Some("work") && native.args.iter().any(|arg| arg == "label=kept"));
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn logs_belong_to_the_service_that_was_asked_when_the_selection_moves() {
        let rows = ["db", "web"].map(|name| service_row(name, serde_json::json!({})));
        let mut state = services(serde_json::json!(rows));
        state.selected = Some(1);
        assert_eq!(state.action("logs").unwrap().profile.as_deref(), Some("web"));
        state.move_by(-1);
        let answer = serde_json::json!({"profile": "web", "lines": ["x"], "truncated": false});
        state.accept(Ok(answer.clone()));
        assert!(rendered(&state, 120, 32).join("\n").contains("Profile web"));
        assert_eq!(state.action("stop").unwrap().profile.as_deref(), Some("web"));
        // Also when a filter hides it by then.
        state.detail = None;
        state.selected = Some(0);
        state.filter = "db".into();
        state.accept(Ok(answer));
        assert_eq!(state.action("stop").unwrap().profile.as_deref(), Some("web"));
    }
    #[test]
    fn a_confirmed_stop_of_a_service_never_ends_a_distribution() {
        let request = |action: &str, service| Request {
            words: vec!["vm".into(), action.into()],
            profile: Some("Debian".into()),
            service,
            ..Request::default()
        };
        for action in ["start", "stop"] {
            for (confirmed, now) in [(true, true), (false, false), (true, false), (false, true)] {
                let told = still_confirmed(&request(action, confirmed), Platform::Wsl, |_| now);
                assert_eq!(told.map_err(|failure| failure.code), if confirmed == now { Ok(()) } else { Err("conflict".into()) });
            }
        }
        // `vm delete` also ends what a service has left, and never a distribution.
        assert!(still_confirmed(&request("delete", false), Platform::Wsl, |_| true).is_ok());
        assert!(still_confirmed(&request("stop", true), Platform::MacVm, |_| false).is_ok());
    }
    #[test]
    fn a_service_of_kubernetes_is_found_by_its_name() {
        let mut state = State::new(Request::default());
        state.data = serde_json::json!([
            {"kind": "Service", "metadata": {"name": "web", "namespace": "default"}, "spec": {}},
            {"kind": "Service", "metadata": {"name": "db", "namespace": "default"}, "spec": {}},
        ]);
        state.native = Some(crate::native::parse("kubectl get service", &state).unwrap());
        state.filter = "web".into();
        assert_eq!(state.rows().len(), 1);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_confirmation_says_what_the_change_does_to_a_service() {
        let mut state = services(serde_json::json!([service_row("web", serde_json::json!({}))]));
        for (action, impact) in [
            ("start", "wait until it answers"),
            ("stop", "Its data disk and settings are kept"),
            ("delete", "vm apply brings it back"),
            ("reset", "every file written outside the data disk is lost"),
        ] {
            let request = state.action(action).unwrap();
            assert!(request.service && request.profile.as_deref() == Some("web"));
            let text = confirmation(&request, 400).join("\n");
            assert!(text.contains(impact) && !text.contains("container") && !text.contains("Docker"), "{text}");
        }
        let purge = confirmation(&state.purge().unwrap(), 400).join("\n");
        assert!(purge.contains("data disk with everything on it") && !purge.contains("container"), "{purge}");
        let logs = state.action("logs").unwrap();
        assert!(!logs.follow && !logs.mutates() && logs.operation() == "vm logs");
        state.edit_settings();
        assert!(state.input.is_none() && state.message.contains(":vm apply --profile web"), "{}", state.message);
        // The profile of a Docker VM keeps its own text.
        state.accept(Ok(serde_json::json!([{"name": "work", "state": "stopped", "dockerStatus": "unavailable"}])));
        state.selected = Some(0);
        assert!(state.action("stop").unwrap().impact().contains("containers"));
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn service_logs_are_lines_that_open_at_their_end() {
        let mut state = services(serde_json::json!([service_row("web", serde_json::json!({}))]));
        let lines: Vec<_> = (0..50).map(|line| format!("line {line}")).collect();
        state.accept(Ok(serde_json::json!({"profile": "web", "lines": lines, "truncated": true})));
        let text = state.detail.clone().unwrap();
        assert!(text.starts_with("(earlier lines are left out)\nline 0\n") && text.ends_with("line 49\n"), "{text}");
        assert!(rendered(&state, 120, 32).join("\n").contains("line 49"));
        state.accept(Ok(serde_json::json!({"profile": "web", "lines": ["a\nb\u{1b}[31mc"], "truncated": false})));
        assert_eq!((state.detail.as_deref(), state.scroll), (Some("a b\u{1b}[31mc\n"), 0));
        assert!(!rendered(&state, 120, 32).join("").contains('\x1b'));
        state.accept(Ok(serde_json::json!({"profile": "web", "lines": [], "truncated": false})));
        assert_eq!(state.detail.as_deref(), Some("The service has printed nothing."));
    }
    #[test]
    fn a_service_as_docker_target_is_named_as_the_reason() {
        let status = serde_json::json!({"kind": "Service", "name": "web", "state": "running"});
        for code in [crate::native::DOCKER_UNREACHABLE, "cliFailed"] {
            let failure = hamn_query_failure("web", Some(&status), Failure::new(code, "docker exited 1"));
            assert_eq!(failure.code, VM_NOT_READY);
            assert!(failure.message.starts_with("profile web is a service, and a service VM has no Docker. v shows"), "{}", failure.message);
        }
    }
    #[test]
    fn failed_hamn_query_explains_a_vm_that_is_not_ready() {
        let cli = || {
            Failure::new(
                crate::native::DOCKER_UNREACHABLE,
                "docker exited 1: Cannot connect to the Docker daemon",
            )
        };
        for (vm, docker, expected) in [
            (
                "stopped",
                "unavailable",
                "Hamn VM work is not running (stopped). Press s to start it",
            ),
            (
                "unknown",
                "unavailable",
                "Hamn VM work is not running (unknown). Press s to start it",
            ),
            (
                "stopping",
                "unavailable",
                "Hamn VM work is not running (stopping). Press s to start it",
            ),
            (
                "starting",
                "unavailable",
                "Hamn VM work is starting; the list appears when Docker is ready.",
            ),
            (
                "running",
                "preparing",
                "Hamn VM work is starting; the list appears when Docker is ready.",
            ),
            (
                "running",
                "unavailable",
                "Docker is unavailable in Hamn VM work. Press s to repair it.",
            ),
            (
                "stopped",
                "recoveryRequired",
                "Hamn VM work needs recovery. Press s to repair it.",
            ),
            (
                "running",
                "recoveryRequired",
                "Hamn VM work needs recovery. Press s to repair it.",
            ),
        ] {
            let status = serde_json::json!({"state": vm, "dockerStatus": docker});
            let failure = hamn_query_failure("work", Some(&status), cli());
            assert_eq!(failure.code, VM_NOT_READY, "{vm}/{docker}");
            assert!(
                failure.message.starts_with(expected),
                "{vm}/{docker}: {}",
                failure.message
            );
            assert!(
                !failure.message.contains("Cannot connect"),
                "{}",
                failure.message
            );
        }
        // A status without fields cannot claim that Docker is ready.
        let failure = hamn_query_failure("work", Some(&Value::Null), cli());
        assert_eq!(failure.code, VM_NOT_READY);
        assert!(
            failure.message.contains("not running (unknown)"),
            "{}",
            failure.message
        );
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_service_whose_configuration_cannot_be_read_stays_a_service() {
        let mut state = services(serde_json::json!([{"kind": "Service", "name": "bad", "state": "asleep",
            "directory": "/Users/me/.hamn/bad", "configurationError": "cpus is required"}]));
        state.selected = Some(0);
        assert_eq!(label(&state.selected().unwrap()).trim_end(), "bad  asleep  unreadable configuration: cpus is required");
        assert!(crate::tui_keys::hints(&state).iter().any(|(key, action)| *key == "l" && *action == "logs"));
        let stop = state.action("stop").unwrap();
        assert!(stop.service && !stop.impact().contains("container"), "{}", stop.impact());
        assert!(state.enter().unwrap().is_none());
        let detail = state.detail.take().unwrap();
        for text in ["Service: bad", "VM: asleep", "cannot be read: cpus is required", "t stops the service"] {
            assert!(detail.contains(text), "{text}: {detail}");
        }
        assert!(!detail.contains("null"), "{detail}");
    }
    #[test]
    fn a_profile_whose_configuration_cannot_be_read_says_why_and_offers_no_settings() {
        let readable = serde_json::json!({"name": "external", "state": "stopped", "dockerStatus": "unavailable",
            "cpus": 2, "memoryMiB": 2048, "diskGiB": 60});
        // What `vm list` holds for a profile it could not read: no settings.
        let unreadable = serde_json::json!({"name": "old", "state": "running", "directory": "/Users/me/.hamn/old",
            "configurationError": "unknown configuration key: kubernetes"});
        let reason = "unreadable configuration: unknown configuration key: kubernetes";

        // The row keeps the state of the VM and adds the reason, in the VM
        // panel and, marked as a Hamn profile, in the environment picker.
        assert_eq!(label(&unreadable).trim_end(), format!("old  running  {reason}"));
        let mut picked = unreadable.clone();
        picked["environmentKind"] = "hamn".into();
        assert_eq!(label(&picked).trim_end(), format!("old  Hamn profile  running  {reason}"));
        assert_eq!(label(&readable), "external  stopped  unavailable");

        let mut state = State::new(Request::default());
        state.view("vm").unwrap();
        state.accept(Ok(serde_json::json!([readable, unreadable])));
        assert!(state.vm_panel());

        // Enter and `c` on the unreadable profile show why and where the
        // file is, and offer no command made of settings that do not exist.
        state.selected = Some(1);
        assert!(state.enter().unwrap().is_none());
        let detail = state.detail.take().unwrap();
        assert!(detail.contains("Configuration: cannot be read: unknown configuration key: kubernetes"), "{detail}");
        assert!(detail.contains("File: /Users/me/.hamn/old/config.yaml"), "{detail}");
        assert!(!detail.contains("CPU") && !detail.contains("null"), "{detail}");
        state.edit_settings();
        assert_eq!(state.detail.take().as_deref(), Some(detail.as_str()));
        assert!(state.input.is_none());

        // A profile that reads keeps its detail and its prefilled command.
        state.selected = Some(0);
        assert!(state.enter().unwrap().is_none());
        assert!(state.detail.take().unwrap().contains("CPU: 2\nMemory: 2048 MiB\nDisk: 60 GiB"));
        state.edit_settings();
        assert!(state.detail.is_none());
        assert_eq!(
            state.input,
            Some((':', "vm configure --profile external --cpu 2 --memory 2 --disk 60".to_owned()))
        );
    }
    #[test]
    fn the_header_says_why_the_status_of_a_profile_is_unavailable() {
        let header = |runtime: Value, width: u16| {
            let mut state = State::new(Request::default());
            state.native = Some(crate::native::parse("ps", &state).unwrap());
            state.runtime = runtime;
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            terminal.draw(|f| draw(f, &state)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.height)
                .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let unreadable = "cannot read the configuration of profile default: unknown configuration key: kubernetes";
        // The failure of the status is what the header shows: neither the
        // VM, which can be running, nor Docker was observed.
        let lines = header(serde_json::json!({"statusError": unreadable}), 120);
        assert!(lines.iter().any(|line| line.contains("VM: status unavailable | Docker: status unavailable")), "{lines:?}");
        // The reason takes the full width, under the keys of a wide terminal.
        assert!(lines.iter().any(|line| line.contains(&format!("Status: {unreadable}"))), "{lines:?}");
        assert!(!lines.iter().any(|line| line.contains("not created") || line.contains("Connection unavailable")), "{lines:?}");
        // At 80 columns the sentence takes a second line and keeps the rule,
        // which is its end.
        let lines = header(serde_json::json!({"statusError": unreadable}), 80);
        let first = lines.iter().position(|line| line.contains("Status: cannot read the configuration")).unwrap();
        assert!(lines[first + 1].starts_with("key: kubernetes"), "{lines:?}");
        assert!(!lines.iter().any(|line| line.contains('…')), "{lines:?}");
        // A longer reason is cut after its second line: the header must
        // leave room for the rows.
        let long = format!("{unreadable} {}", "x".repeat(300));
        let lines = header(serde_json::json!({"statusError": long}), 80);
        let reason: Vec<_> = lines.iter().filter(|line| line.contains("Status: ") || line.contains("xxxx") || line.contains("kubernetes")).collect();
        assert_eq!(reason.len(), 2, "{lines:?}");
        assert!(reason[1].starts_with("key: kubernetes") && reason[1].contains('…'), "{lines:?}");
        assert!(!lines.iter().any(|line| line.contains("resize terminal")), "{lines:?}");
        // An observed status is shown as before.
        let lines = header(serde_json::json!({"state": "stopped", "dockerStatus": "unavailable"}), 120);
        assert!(lines.iter().any(|line| line.contains("VM: stopped | Docker: Connection unavailable")), "{lines:?}");
        assert!(!lines.iter().any(|line| line.contains("Status:")), "{lines:?}");
    }
    #[test]
    fn x_in_the_vm_panel_asks_to_reset_the_selected_profile_disk() {
        let mut state = State::new(Request::default());
        state.view("vm").unwrap();
        state.accept(Ok(serde_json::json!([
            {"name": "other", "state": "stopped", "dockerStatus": "unavailable"},
            {"name": "work", "state": "running", "dockerStatus": "recoveryRequired"}
        ])));
        assert!(state.vm_panel());
        state.selected = Some(1);
        let request = state.action("reset").unwrap();
        assert_eq!(request.operation(), "vm reset");
        assert_eq!(request.profile.as_deref(), Some("work"));
        // A mutation: the TUI confirms it with this impact before it runs.
        assert!(request.mutates() && request.yes);
        let impact = request.impact();
        assert!(impact.contains("permanently delete its disk") && impact.contains("every container, image, volume and file"), "{impact}");
        assert!(impact.contains("profile settings and shared host directories are kept"), "{impact}");
    }
    #[test]
    fn capital_x_in_the_vm_panel_asks_to_purge_the_selected_profile() {
        let mut state = State::new(Request::default());
        state.view("vm").unwrap();
        state.accept(Ok(serde_json::json!([
            {"name": "other", "state": "stopped", "dockerStatus": "unavailable"},
            {"name": "work", "state": "stopped", "dockerStatus": "unavailable"}
        ])));
        state.selected = Some(1);
        assert!(crate::tui_keys::hints(&state).contains(&("X", "purge")));
        let request = state.purge().unwrap();
        assert_eq!(request.operation(), "vm delete");
        assert_eq!(request.profile.as_deref(), Some("work"));
        assert!(request.purge && request.mutates() && request.yes);
        let impact = request.impact();
        assert!(impact.contains("permanently delete the profile") && impact.contains("Shared host directories are kept"), "{impact}");
        let soft = state.action("delete").unwrap();
        assert!(!soft.purge && soft.impact().contains("preserved"), "{}", soft.impact());
        let typed = state.view("vm delete --profile work --purge").unwrap();
        assert!(typed.purge && typed.mutates() && typed.impact() == impact);
    }
    #[test]
    fn a_damaged_guest_disk_is_shown_instead_of_the_repair_offer() {
        let header = |runtime: Value, width: u16| {
            let mut state = State::new(Request::default());
            state.native = Some(crate::native::parse("ps", &state).unwrap());
            state.runtime = runtime;
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            terminal.draw(|f| draw(f, &state)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.height)
                .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let evidence = "the guest cannot read its disk: /bin/bash: Input/output error";
        let damaged = serde_json::json!({"state": "running", "dockerStatus": "recoveryRequired",
            "guestFilesystem": {"state": "unreadable", "detail": evidence, "observedAt": 1}});
        // The VM line stays; the evidence follows at full width, and the
        // keys offer the VM panel, where x resets the disk, instead of a
        // start that cannot repair it.
        for width in [120, 80] {
            let lines = header(damaged.clone(), width);
            assert!(lines.iter().any(|line| line.contains("VM: running | Docker: Recovery required")), "{lines:?}");
            // At 80 columns the sentence breaks between words onto a second line.
            let joined = lines.iter().map(|line| line.trim_end()).collect::<Vec<_>>().join(" ");
            assert!(joined.contains(&format!("Guest disk damaged: {evidence}")), "{lines:?}");
            assert!(!lines.iter().any(|line| line.trim_end().ends_with("erro")), "{lines:?}");
            let text = lines.join("\n");
            assert!(text.contains("<v> VM: reset disk") && !text.contains("<s> start"), "{text}");
        }
        // Each damaged state is evidence. The sentence gets two lines at
        // full width and is cut after them.
        for state in ["errorsRecorded", "readOnly"] {
            let mut status = damaged.clone();
            status["guestFilesystem"]["state"] = state.into();
            status["guestFilesystem"]["detail"] = "ext4 recorded 3 errors since its last complete check, the first at 2026-10-01T01:43:12Z and the last at 2026-10-14T09:00:00Z".into();
            let lines = header(status.clone(), 80);
            let first = lines.iter().position(|line| line.contains("Guest disk damaged: ext4 recorded 3")).unwrap();
            assert!(lines[first + 1].contains("2026-10-14T09:00:00Z"), "{state}: {lines:?}");
            assert!(!lines.iter().any(|line| line.contains('…')), "{state}: {lines:?}");
            status["guestFilesystem"]["detail"] = format!("{} {}", status["guestFilesystem"]["detail"].as_str().unwrap(), "x".repeat(300)).into();
            let lines = header(status, 80);
            let first = lines.iter().position(|line| line.contains("Guest disk damaged: ext4 recorded 3")).unwrap();
            assert!(lines[first + 1].contains('…') && !lines[first + 2].contains("xxxx"), "{state}: {lines:?}");
        }
        // A record that cannot be validated is no evidence: a start checks
        // the disk again, so the keys keep offering it.
        let mut unknown = damaged.clone();
        unknown["guestFilesystem"] = serde_json::json!({"state": "unknown",
            "detail": "cannot validate guest-filesystem.json: Invalid argument", "observedAt": null});
        let text = header(unknown, 120).join("\n");
        assert!(text.contains("Guest disk not known to be damaged: cannot validate guest-filesystem.json"), "{text}");
        assert!(text.contains("<s> start VM") && !text.contains("reset disk"), "{text}");
        // Without a record, the header is as it was.
        let mut clean = damaged.clone();
        clean["guestFilesystem"] = Value::Null;
        let text = header(clean, 120).join("\n");
        assert!(text.contains("VM: running | Docker: Recovery required") && text.contains("<s> start VM"), "{text}");
        assert!(!text.contains("Guest disk"), "{text}");

        // A Docker list that fails names the damage instead of `s`.
        let failure = hamn_query_failure("work", Some(&damaged), Failure::new(crate::native::DOCKER_UNREACHABLE, "docker exited 1: Cannot connect"));
        assert_eq!(failure.code, VM_NOT_READY);
        assert_eq!(failure.message, "The guest disk of Hamn VM work is damaged. v, then x resets the disk.");
        // It fits the one-line message area of an 80-column terminal.
        assert!(failure.message.chars().count() <= 78, "{}", failure.message);
        // Errors that a start could not fix anyway keep their message.
        let usage = hamn_query_failure("work", Some(&damaged), Failure::new("cliError", "docker exited 125: unknown flag"));
        assert_eq!(usage.message, "docker exited 125: unknown flag");

        // The VM panel row, its detail and their keys.
        let mut row = damaged.clone();
        row["name"] = "work".into();
        row["cpus"] = 2.into();
        row["memoryMiB"] = 2048.into();
        row["diskGiB"] = 60.into();
        assert_eq!(label(&row), "work  running  recoveryRequired  guest disk damaged");
        assert_eq!(label_tone(&row), theme::Tone::Failed);
        let detail = profile_detail(&row);
        assert!(detail.contains(&format!("Disk: 60 GiB\nGuest disk: damaged\nEvidence: {evidence}\n\nStarting the VM cannot repair this disk; x deletes it and everything in the VM, and the next start creates a new one.")), "{detail}");
        let mut panel = State::new(Request::default());
        panel.view("vm").unwrap();
        panel.accept(Ok(serde_json::json!([row.clone()])));
        let keys = crate::tui_keys::hints(&panel);
        assert!(keys.contains(&("x", "reset disk")) && keys.contains(&("s", "start")), "{keys:?}");
        assert!(panel.enter().unwrap().is_none());
        let keys = crate::tui_keys::hints(&panel);
        assert!(keys.contains(&("x", "reset disk")) && keys.contains(&("s", "start")), "{keys:?}");
        // The detail shows the damage as a red state.
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &panel)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        let start = text.find("Guest disk: damaged").unwrap() + "Guest disk: ".len();
        let index = text[..start].chars().count();
        let width = usize::from(buffer.area.width);
        assert_eq!(buffer[((index % width) as u16, (index / width) as u16)].fg, Color::Red);
        // Without damage the keys offer the repair, and the detail is as it was.
        row["guestFilesystem"] = Value::Null;
        assert_eq!(label(&row), "work  running  recoveryRequired");
        assert!(profile_detail(&row).ends_with("Disk: 60 GiB"));
        panel.detail = None;
        panel.accept(Ok(serde_json::json!([row])));
        assert!(crate::tui_keys::hints(&panel).contains(&("s", "start/repair")));
    }
    #[test]
    fn a_guest_kernel_panic_is_shown_with_its_reason_until_the_next_start() {
        let header = |runtime: Value, width: u16| {
            let mut state = State::new(Request::default());
            state.native = Some(crate::native::parse("ps", &state).unwrap());
            state.runtime = runtime;
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            terminal.draw(|f| draw(f, &state)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.height)
                .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
        };
        let reason = "corrupted stack end detected inside scheduler";
        // vmrun recorded the panic at 2026-10-16T06:55:36Z and stopped the VM.
        let panicked = serde_json::json!({"state": "stopped", "dockerStatus": "unavailable",
            "guestFilesystem": null,
            "guestKernelPanic": {"state": "panicked", "detail": reason, "observedAt": 1792133736}});
        let sentence = format!("Guest kernel panicked at 2026-10-16T06:55:36Z: {reason}; the report is in logs/serial.log");
        // The VM line stays; the sentence follows at full width, in at most
        // two lines, and the keys still offer the start.
        for width in [120, 80] {
            let lines = header(panicked.clone(), width);
            assert!(lines.iter().any(|line| line.contains("VM: stopped | Docker: Connection unavailable")), "{lines:?}");
            let joined = lines.iter().map(|line| line.trim_end()).collect::<Vec<_>>().join(" ");
            assert!(joined.contains(&sentence), "{width}: {lines:?}");
            let text = lines.join("\n");
            assert!(text.contains("<s> start VM") && !text.contains("reset disk"), "{text}");
        }
        // A panic that printed no reason still says when it happened.
        let mut silent = panicked.clone();
        silent["guestKernelPanic"]["detail"] = "".into();
        let text = header(silent, 120).join("\n");
        assert!(text.contains("Guest kernel panicked at 2026-10-16T06:55:36Z: no reason printed; the report is in logs/serial.log"), "{text}");
        // A record that cannot be validated says so, and nothing more.
        let mut unknown = panicked.clone();
        unknown["guestKernelPanic"] = serde_json::json!({"state": "unknown",
            "detail": "cannot validate guest-panic.json: Invalid argument", "observedAt": null});
        let text = header(unknown.clone(), 120).join("\n");
        assert!(text.contains("Guest kernel panic record unreadable: cannot validate guest-panic.json: Invalid argument"), "{text}");
        assert!(!text.contains("Guest kernel panicked"), "{text}");
        // Without a record (after the next start), the header is as it was.
        let mut clean = panicked.clone();
        clean["guestKernelPanic"] = Value::Null;
        let text = header(clean.clone(), 120).join("\n");
        assert!(!text.contains("Guest kernel"), "{text}");
        // A status from a binary that predates the record has no key at all.
        let mut older = clean.clone();
        older.as_object_mut().unwrap().remove("guestKernelPanic");
        assert!(guest_kernel_panic(&older).is_none());

        // A Docker list that fails says why the VM is stopped and how to run it.
        let failure = hamn_query_failure("work", Some(&panicked), Failure::new(crate::native::DOCKER_UNREACHABLE, "docker exited 1: Cannot connect"));
        assert_eq!(failure.code, VM_NOT_READY);
        assert_eq!(failure.message, "Hamn VM work stopped after a guest kernel panic. Press s to start it.");
        assert!(failure.message.chars().count() <= 78, "{}", failure.message);
        // While a start runs again, the record is about to go: the usual message.
        let mut starting = panicked.clone();
        starting["state"] = "starting".into();
        let failure = hamn_query_failure("work", Some(&starting), Failure::new(crate::native::DOCKER_UNREACHABLE, "docker exited 1: Cannot connect"));
        assert!(failure.message.contains("is starting"), "{}", failure.message);
        // A record that cannot be validated is no reason to name a panic.
        let failure = hamn_query_failure("work", Some(&unknown), Failure::new(crate::native::DOCKER_UNREACHABLE, "docker exited 1: Cannot connect"));
        assert!(failure.message.contains("is not running (stopped)"), "{}", failure.message);
        // Errors that a start could not fix anyway keep their message.
        let usage = hamn_query_failure("work", Some(&panicked), Failure::new("cliError", "docker exited 125: unknown flag"));
        assert_eq!(usage.message, "docker exited 125: unknown flag");

        // The VM panel row and its detail.
        let mut row = panicked.clone();
        row["name"] = "work".into();
        row["cpus"] = 2.into();
        row["memoryMiB"] = 2048.into();
        row["diskGiB"] = 60.into();
        assert_eq!(label(&row), "work  stopped  unavailable  guest kernel panicked");
        assert_eq!(label_tone(&row), theme::Tone::Failed);
        let detail = profile_detail(&row);
        assert!(detail.ends_with(&format!("Disk: 60 GiB\nGuest kernel: panicked\nPanicked at: 2026-10-16T06:55:36Z\nReason: {reason}\n\nThe panic report is in logs/serial.log (logs/serial.previous.log after the next start); s starts the VM.")), "{detail}");
        let mut panel = State::new(Request::default());
        panel.view("vm").unwrap();
        panel.accept(Ok(serde_json::json!([row.clone()])));
        // A start runs the VM again, as for any stopped VM.
        assert!(crate::tui_keys::hints(&panel).contains(&("s", "start/repair")));
        assert!(panel.enter().unwrap().is_none());
        // The detail shows the panic as a red state.
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &panel)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        let start = text.find("Guest kernel: panicked").unwrap() + "Guest kernel: ".len();
        let index = text[..start].chars().count();
        let width = usize::from(buffer.area.width);
        assert_eq!(buffer[((index % width) as u16, (index / width) as u16)].fg, Color::Red);
        // An unreadable record is shown as such in the detail, without the red state.
        let mut unreadable = row.clone();
        unreadable["guestKernelPanic"] = unknown["guestKernelPanic"].clone();
        assert_eq!(label(&unreadable), "work  stopped  unavailable");
        assert_eq!(label_tone(&unreadable), theme::Tone::Done);
        assert!(profile_detail(&unreadable).ends_with("Guest kernel: last panic record cannot be read\nEvidence: cannot validate guest-panic.json: Invalid argument"));
        // Without a record, the row and its detail are as they were.
        row["guestKernelPanic"] = Value::Null;
        assert_eq!(label(&row), "work  stopped  unavailable");
        assert_eq!(label_tone(&row), theme::Tone::Done);
        assert!(profile_detail(&row).ends_with("Disk: 60 GiB"));
    }
    #[test]
    fn failed_hamn_query_keeps_errors_that_starting_the_vm_cannot_fix() {
        let stopped = serde_json::json!({"state": "stopped", "dockerStatus": "unavailable"});
        let ready = serde_json::json!({"state": "running", "dockerStatus": "ready"});
        // recoveryRequired comes from the operation record while Docker may work.
        let recovery = serde_json::json!({"state": "running", "dockerStatus": "recoveryRequired"});
        let unreachable = crate::native::DOCKER_UNREACHABLE;
        for (status, code, message) in [
            // An unreadable profile proves nothing about the VM.
            (
                None,
                unreachable,
                "docker exited 1: failed to connect to the docker API at",
            ),
            (
                Some(&ready),
                unreachable,
                "docker exited 1: error during connect: EOF",
            ),
            // native::query reports these as cliError; the daemon never answered.
            (
                Some(&stopped),
                "cliError",
                "docker exited 125: unknown flag: --bogus-flag",
            ),
            (
                Some(&stopped),
                "cliError",
                "docker exited 1: docker: unknown command: docker compose",
            ),
            (
                Some(&stopped),
                "cliError",
                "CLI output exceeds 16 MiB; / filters fetched rows only.",
            ),
            (
                Some(&recovery),
                "cliError",
                "docker exited 125: unknown flag: --bogus-flag",
            ),
            (
                Some(&stopped),
                "cliUnavailable",
                "docker: No such file or directory",
            ),
            (
                Some(&stopped),
                "cliProtocol",
                "expected value at line 1 column 1",
            ),
        ] {
            let failure = hamn_query_failure("work", status, Failure::new(code, message));
            assert_eq!(
                (failure.code.as_str(), failure.message.as_str()),
                (code, message)
            );
        }
    }
    #[test]
    fn vm_not_ready_clears_rows_and_shows_guidance_until_docker_answers() {
        let mut state = State::new(Request::default());
        state.native = Some(crate::native::parse("ps", &state).unwrap());
        let rows = serde_json::json!([{"ID":"a", "Names":"alpha"}, {"ID":"b", "Names":"beta"}]);
        state.accept(Ok(rows.clone()));
        state.move_by(1);
        let guidance = "Hamn VM default is not running (stopped). Press s to start it; the list appears when Docker is ready.";
        state.refreshing = true;
        state.accept(Err(Failure::new(VM_NOT_READY, guidance)));
        assert!(!state.refreshing && !state.loading);
        assert!(state.rows().is_empty() && state.selected().is_none());
        assert_eq!(state.message, guidance);
        assert_eq!(state.action("stop").unwrap_err().code, "staleData");
        // The cleared table still renders with the old selection index.
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &state)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            text.contains("Press s to start it") && !text.contains("beta"),
            "{text}"
        );
        state.accept(Ok(rows));
        assert!(!state.stale && state.message.is_empty());
        assert_eq!(state.selected().unwrap()["ID"], "a");
    }
    #[test]
    fn automatic_refresh_of_unchanged_rows_redraws_no_cell() {
        let screen = |state: &State| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
            terminal.draw(|frame| draw(frame, state)).unwrap();
            terminal.backend().buffer().clone()
        };
        let last_ok: jiff::Timestamp = "2026-09-30T05:12:33Z".parse().unwrap();
        let rows = serde_json::json!([{"ID":"a", "Names":"alpha", "State":"running"}]);
        let runtime = serde_json::json!({"type":"runtimeStatus",
            "data":{"state":"running", "dockerStatus":"ready"}});
        let mut state = State::new(Request::default());
        state.native = Some(crate::native::parse("ps", &state).unwrap());
        state.accept(Ok(runtime.clone()));
        state.accept(Ok(rows.clone()));
        state.connection_status = "Available".into();
        state.refresh.last_success = Some(last_ok);
        let before = screen(&state);
        // The same sequence the TUI applies to a periodic refresh.
        state.refreshing = true;
        assert_eq!(
            screen(&state),
            before,
            "starting a refresh changed the screen"
        );
        state.accept(Ok(runtime));
        state.refresh.complete(true, std::time::Instant::now());
        state.refresh.last_success = Some(last_ok);
        state.accept(Ok(rows));
        assert_eq!(
            screen(&state),
            before,
            "an unchanged result changed the screen"
        );
        // A load that replaces the view still shows that it is running.
        state.loading = true;
        let loading = screen(&state);
        assert_ne!(loading, before);
        let text: String = loading.content().iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains("[loading]"), "{text}");
    }
    #[test]
    fn environment_picker_never_interprets_context_names_as_vm_profiles() {
        let mut state = State::new(Request::default());
        state.view("vm").unwrap();
        assert!(state.vm_panel());
        state.open_picker();
        state.environment_picker = true;
        state.accept(Ok(serde_json::json!([
            {"name":"shared", "environmentKind":"hamn", "state":"running", "dockerStatus":"ready"},
            {"name":"shared", "environmentKind":"docker", "endpoint":"unix:///external.sock"}
        ])));
        assert!(!state.vm_panel());
        for selected in [0, 1] {
            state.selected = Some(selected);
            for action in ["start", "stop", "delete", "restart", "logs", "stats"] {
                assert_eq!(state.action(action).unwrap_err().code, "selectEnvironment");
            }
        }
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| draw(frame, &state)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for marker in [
            "shared  Hamn profile",
            "shared  Docker context",
            "unix:///external.sock",
            "<Enter> select",
        ] {
            assert!(screen.contains(marker), "{screen}");
        }
        assert!(!screen.contains("<v> VM settings"));
        assert!(!screen.contains("<t> stop"));
        assert!(state.cancel_picker());
        assert!(state.vm_panel());
        state.data = serde_json::json!([{"name":"shared"}]);
        assert_eq!(
            state.action("stop").unwrap().profile.as_deref(),
            Some("shared")
        );
        state.native = Some(crate::native::parse("docker --context external ps", &state).unwrap());
        assert!(!state.vm_panel()); // A stale vm-list request cannot enable configure in a native view.
    }
    #[test]
    fn long_failure_header_keeps_normal_size_resource_and_scrollable_log_visible() {
        for diagnostic in [
            "x".repeat(8192),
            "긴 작업 진단 ".repeat(400),
            "first\nsecond\n".repeat(300),
        ] {
            let mut state = State::new(Request::default());
            state.show_all = true;
            state.data = serde_json::json!([{"name":"still-browsable"}]);
            state.operation_status = format!("outcomeUnknown: {diagnostic}");
            state.operation_log = "full log retained".into();
            state
                .uncertain
                .push(serde_json::json!({"profile":"owned", "error":diagnostic}));
            let original = state.operation_status.clone();
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            terminal.draw(|frame| draw(frame, &state)).unwrap();
            let screen: String = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(screen.contains("still-browsable"), "{screen}");
            assert!(screen.contains("! log"), "{screen}");
            state.show_operation = true;
            let mut found = false;
            for _ in 0..40 {
                terminal.draw(|frame| draw(frame, &state)).unwrap();
                let screen: String = terminal
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|cell| cell.symbol())
                    .collect();
                assert!(!screen.contains("resize terminal"), "{screen}");
                if screen.contains("full log retained") {
                    found = true;
                    break;
                }
                state.move_by(20);
            }
            assert!(
                found,
                "full operation log must remain reachable by scrolling"
            );
            assert_eq!(state.operation_status, original);
            assert_eq!(state.uncertain[0]["error"], diagnostic);
        }
    }

    #[test]
    fn operation_log_navigation_scrolls_text_without_moving_resource_selection() {
        let mut state = State::new(Request::default());
        state.data = serde_json::json!([{"ID":"first", "State":"running"}, {"ID":"second", "State":"running"}]);
        state.selected = Some(1);
        state.show_operation = true;
        state.move_by(20);
        assert_eq!((state.scroll, state.selected), (20, Some(1)));
        state.move_by(-30);
        assert_eq!((state.scroll, state.selected), (0, Some(1)));
        state.show_operation = false;
        state.move_by(-1);
        assert_eq!(state.selected, Some(0));
    }
    #[test]
    fn workspaces_keep_selection_and_do_not_show_vm_controls_in_kubernetes() {
        let mut containers = State::for_workspace(Request::default(), Workspace::Containers);
        containers.data = serde_json::json!([{"Names":["running"],"State":"running"}, {"Names":["stopped"],"State":"exited"}]);
        assert_eq!(containers.rows().len(), 1);
        containers.show_all = true;
        containers.selected = Some(1);
        let mut kubernetes = State::for_workspace(
            Request {
                kubeconfig: Some("/no-such-hamn-test-config".into()),
                ..Default::default()
            },
            Workspace::Kubernetes,
        );
        assert_eq!(kubernetes.request.operation(), "k8s contexts list");
        assert!(kubernetes.request.profile.is_none());
        std::mem::swap(&mut containers, &mut kubernetes);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        terminal.draw(|f| draw(f, &containers)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("[Kubernetes]"));
        assert!(!text.contains("VM settings") && !text.contains("Hamn profile"));
        std::mem::swap(&mut containers, &mut kubernetes);
        assert_eq!(containers.selected, Some(1));
        assert_eq!(containers.rows().len(), 2);
    }

    #[test]
    fn direct_details_keep_a_clean_list_request_for_escape_and_refresh() {
        for command in [
            "vm status",
            "vm env",
            "docker containers inspect sample",
            "docker containers stats sample",
            "docker containers logs sample --follow",
            "k8s pods inspect sample --uid original",
            "k8s pods logs sample --follow --container app --previous",
        ] {
            let mut state = State::new(Request {
                context: Some("dev".into()),
                namespace: Some("work".into()),
                ..Default::default()
            });
            let dispatched = state.view(command).unwrap();
            assert_ne!(dispatched.words.last().unwrap(), "list");
            assert_eq!(state.request.words.last().unwrap(), "list");
            assert_eq!(state.request.profile, dispatched.profile);
            assert_eq!(state.request.context, dispatched.context);
            assert_eq!(state.request.namespace, dispatched.namespace);
            assert!(state.request.name.is_none() && state.request.uid.is_none());
            assert!(state.request.container.is_none());
            assert!(!state.request.follow && !state.request.watch && !state.request.previous);
            state.request.validate().unwrap();
            state.accept(Ok(serde_json::json!({"yaml":"detail"})));
            state.detail = None; // Esc clears the detail before the next refresh.
            state.accept(Ok(serde_json::json!([{"metadata":{"name":"sample", "uid":"original", "namespace":"work"}, "Id":"sample", "name":"default", "State":"running"}])));
            assert_eq!(state.rows().len(), 1);
            assert!(
                state
                    .action(if state.request.words[0] == "vm" {
                        "status"
                    } else {
                        "inspect"
                    })
                    .is_ok()
            );
        }
    }

    #[test]
    fn switching_context_uses_its_namespace_unless_explicitly_overridden() {
        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let path =
            std::env::temp_dir().join(format!("hamn-tui-context-{}.json", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let _fixture = Fixture(path.clone());
        use std::io::Write;
        file.write_all(br#"{"apiVersion":"v1","kind":"Config","contexts":[{"name":"new","context":{"cluster":"cluster","namespace":"new-ns"}}]}"#).unwrap();
        let mut state = State::new(Request {
            context: Some("old".into()),
            namespace: Some("old-ns".into()),
            kubeconfig: Some(path.to_str().unwrap().into()),
            ..Default::default()
        });
        let request = state.view("k8s pods list --context new").unwrap();
        assert_eq!(request.namespace.as_deref(), Some("new-ns"));
        let request = state.view("k8s pods list --namespace explicit").unwrap();
        assert_eq!(request.namespace.as_deref(), Some("explicit"));
        let previous = state.request.context.clone();
        assert!(state.view("k8s pods list --context missing").is_err());
        assert_eq!(state.request.context, previous);
    }

    #[test]
    fn explicit_external_query_hides_hamn_controls_without_changing_ui_default() {
        let mut state = State::new(Request::default());
        state.native = Some(crate::native::parse("docker --context external ps", &state).unwrap());
        assert!(!state.hamn_environment());
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| draw(frame, &state)).unwrap();
        let text = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect::<String>();
        assert!(!text.contains("Hamn profile"));
        assert!(!text.contains("<v> VM settings"));
        assert!(text.contains("--context external"));
        state.native = Some(crate::native::parse("ps", &state).unwrap());
        assert!(state.hamn_environment());
    }
    #[test]
    fn picker_cancel_restores_exact_query_and_view_without_rewinding_operations() {
        for (workspace, command, picker) in [
            (
                Workspace::Containers,
                "docker --host unix:///external.sock ps --filter label=app=x",
                "",
            ),
            (Workspace::Containers, "docker --context external ps -a", ""),
            (
                Workspace::Kubernetes,
                "get pods --context explicit --namespace chosen -l app=x",
                "contexts",
            ),
            (
                Workspace::Kubernetes,
                "get deployments -A --field-selector metadata.name=app",
                "ns",
            ),
        ] {
            let mut state = State::new(Request::default());
            state.workspace = workspace;
            state.request.profile = Some("default".into());
            state.request.context = Some("ui-default".into());
            state.native = Some(crate::native::parse(command, &state).unwrap());
            let original_args = state.native.as_ref().unwrap().args.clone();
            let original_request = state.request.clone();
            state.data = serde_json::json!([{"name":"first"}, {"name":"second"}]);
            let original_data = state.data.clone();
            state.selected = Some(1);
            state.filter = "row filter".into();
            state.scroll = 9;
            state.detail = Some("prior detail".into());
            state.connection_status = "Available".into();
            state.show_operation = true;
            state.open_picker();
            assert!(state.data.is_null());
            assert!(state.selected().is_none());
            assert!(state.native.is_none());
            assert!(state.filter.is_empty());
            assert_eq!((state.selected, state.scroll), (Some(0), 0));
            if !picker.is_empty() {
                state.view(picker).unwrap();
            }
            state.data = serde_json::json!([{"name":"picker entry"}]);
            state.open_picker(); // Reopening must retain the original return destination.
            state.accept(Err(Failure::new("fixture", "picker lookup failed")));
            state.runtime = serde_json::json!({"state":"running", "dockerStatus":"ready"});
            state.operation_status = "completed".into();
            state.operation_log = "new log".into();
            state
                .uncertain
                .push(serde_json::json!({"operationId":"unresolved"}));
            assert!(state.cancel_picker());
            assert!(!state.cancel_picker());
            assert_eq!(state.native.as_ref().unwrap().args, original_args);
            assert_eq!(state.request.words, original_request.words);
            assert_eq!(state.request.context, original_request.context);
            assert_eq!(state.request.profile, original_request.profile);
            assert_eq!(state.data, original_data);
            assert_eq!((state.selected, state.scroll), (Some(1), 9));
            assert_eq!(state.filter, "row filter");
            assert_eq!(state.detail.as_deref(), Some("prior detail"));
            assert_eq!(state.connection_status, "Available");
            assert!(!state.stale);
            assert!(state.show_operation);
            assert!(!state.environment_picker);
            assert_eq!(state.runtime["dockerStatus"], "ready");
            assert_eq!(state.operation_status, "completed");
            assert_eq!(state.operation_log, "new log");
            assert_eq!(state.uncertain[0]["operationId"], "unresolved");
        }
    }
    #[test]
    fn picker_commit_and_connection_reload_discard_cancel_destination() {
        for picker in ["contexts", "ns"] {
            let mut state = State::new(Request::default());
            state.workspace = Workspace::Kubernetes;
            state.request.context = Some("ui-default".into());
            state.native =
                Some(crate::native::parse("get pods --context explicit", &state).unwrap());
            state.open_picker();
            state.view(picker).unwrap();
            state.data = serde_json::json!([{"name":"chosen", "namespace":"chosen-ns",
                "metadata":{"name":"chosen-ns"}}]);
            state.filter = "chosen".into();
            state.scroll = 8;
            assert_eq!(state.enter().unwrap().unwrap().operation(), "k8s pods list");
            assert!(!state.cancel_picker());
            assert!(state.filter.is_empty());
            assert_eq!(state.scroll, 0);
            assert_eq!(state.request.namespace.as_deref(), Some("chosen-ns"));
            if picker == "contexts" {
                assert_eq!(state.request.context.as_deref(), Some("chosen"));
            }
        }
        let mut state = State::new(Request::default());
        state.native = Some(crate::native::parse("ps --filter label=old", &state).unwrap());
        state.save_browser();
        state.open_picker();
        state.invalidate_results();
        assert!(!state.cancel_picker());
        assert!(state.browser.is_none());
        assert!(state.data.is_null());
    }
    #[test]
    fn picker_cancel_restores_initial_selector_or_vm_panel_and_keeps_vm_profile_guard() {
        let mut state = State::new(Request::default());
        state.workspace = Workspace::Kubernetes;
        state.view("contexts").unwrap();
        state.open_picker();
        assert!(state.view("ns").is_err());
        assert!(state.cancel_picker());
        assert!(state.native.is_none());
        assert_eq!(state.request.operation(), "k8s contexts list");
        for profile in [None, Some("default".into())] {
            let mut state = State::new(Request {
                profile,
                ..Default::default()
            });
            state.native = Some(crate::native::parse("ps --filter label=kept", &state).unwrap());
            state.save_browser();
            state.view("vm").unwrap();
            state.open_picker();
            assert!(state.cancel_picker());
            assert!(state.native.is_none());
            assert_eq!(state.request.operation(), "vm list");
            state.return_to_browser();
            assert!(
                state
                    .native
                    .as_ref()
                    .unwrap()
                    .args
                    .iter()
                    .any(|a| a == "label=kept")
            );
            state.save_browser();
            state.view("vm").unwrap();
            state.data = serde_json::json!([{"name":"different"}]);
            state.enter().unwrap();
            state.return_to_browser();
            assert_eq!(
                state.native.unwrap().hamn_profile.as_deref(),
                Some("different")
            );
        }
    }
    #[test]
    fn runtime_panel_restores_browser_query_selection_and_filter() {
        let mut state = State::new(Request::default());
        state.request.profile = Some("default".into());
        state.native = Some(crate::native::parse("ps --filter label=app", &state).unwrap());
        state.data = serde_json::json!([{"ID":"a"}, {"ID":"b"}]);
        state.selected = Some(1);
        state.scroll = 4;
        state.filter = "b".into();
        state.save_browser();
        state.native = None;
        state.selected = Some(0);
        state.filter.clear();
        state.return_to_browser();
        assert_eq!(state.selected, Some(1));
        assert_eq!(state.scroll, 4);
        assert_eq!(state.filter, "b");
        assert!(
            state
                .native
                .as_ref()
                .unwrap()
                .args
                .iter()
                .any(|a| a == "label=app")
        );
        state.save_browser();
        state.request.profile = Some("different".into());
        state.return_to_browser();
        assert_eq!(state.selected, Some(0));
        assert!(state.filter.is_empty());
        assert_eq!(
            state.native.unwrap().hamn_profile.as_deref(),
            Some("different")
        );
    }
    #[test]
    fn command_paths_support_quotes_without_shell_expansion() {
        let mut state = State::new(Request::default());
        let request = state
            .view("vm diagnostics --path '/tmp/한글 report.tar'")
            .unwrap();
        assert_eq!(request.path.as_deref(), Some("/tmp/한글 report.tar"));
        assert_eq!(
            split_command(r#"one "two three" 'four\\five' $HOME $(command)"#).unwrap(),
            ["one", "two three", "four\\\\five", "$HOME", "$(command)"]
        );
        assert!(split_command("'unfinished").is_err());
        assert!(split_command("unfinished\\").is_err());
        assert_eq!(split_command("''").unwrap(), [""]);
    }
    #[test]
    fn quoted_templates_preserve_backslashes_and_continuations_preserve_word_boundaries() {
        for (input, expected) in [
            (r#""a\nb\tc\.d""#, vec![r"a\nb\tc\.d"]),
            (r#""\$HOME \`literal\` \\\"""#, vec!["$HOME `literal` \\\""]),
            (r#"'a\nb' a\ b"#, vec![r"a\nb", "a b"]),
            ("one\\\ntwo \\\n three", vec!["onetwo", "three"]),
            ("\\\n", vec![]),
            ("\"\\\n\"", vec![""]),
            ("\"one\ntwo\"", vec!["one\ntwo"]),
            ("a\u{a0}b c\u{2003}d", vec!["a\u{a0}b", "c\u{2003}d"]),
            (r#""$HOME $(literal)""#, vec!["$HOME $(literal)"]),
        ] {
            assert_eq!(split_command(input).unwrap(), expected, "{input:?}");
        }
        for input in ["\"unfinished\\", "\"unfinished\\\n", "unfinished\\"] {
            assert!(split_command(input).is_err(), "{input:?}");
        }
    }
    #[test]
    fn confirmations_read_like_details_and_frame_deletions_in_red() {
        let render = |words: &[&str]| {
            let mut state = State::new(Request::default());
            let mut request = Request {
                words: words.iter().map(|word| (*word).into()).collect(),
                profile: Some("work".into()),
                yes: true,
                ..Default::default()
            };
            if words[0] == "k8s" {
                request.profile = None;
                request.context = Some("dev".into());
                request.namespace = Some("default".into());
                request.name = Some("api".into());
            }
            state.pending = Some(request);
            let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
            terminal.draw(|frame| draw(frame, &state)).unwrap();
            terminal.backend().buffer().clone()
        };
        for (words, red) in [
            (&["vm", "delete"][..], true),
            (&["k8s", "pods", "delete"], true),
            (&["vm", "stop"], false),
        ] {
            let buffer = render(words);
            let border = buffer[(0, 0)].fg;
            assert_eq!(border, if red { Color::Red } else { Color::Yellow }, "{words:?}");
            // The first line says what is confirmed, in bold; field names stand out.
            assert!(buffer[(1, 1)].modifier.contains(Modifier::BOLD), "{words:?}");
            let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
            let impact = text.find("Impact:").unwrap();
            let index = text[..impact].chars().count();
            let width = usize::from(buffer.area.width);
            assert_eq!(
                buffer[((index % width) as u16, (index / width) as u16)].fg,
                crate::tui_detail::key_style().fg.unwrap(),
                "{words:?}"
            );
        }
    }
    #[test]
    fn confirmation_requires_complete_target_and_impact_to_fit() {
        let mut request = Request::try_parse_from([
            "hamn",
            "k8s",
            "pods",
            "delete",
            "api",
            "--context",
            "dev",
            "--namespace",
            "default",
            "--yes",
        ])
        .unwrap();
        request.normalize().unwrap();
        let area = ratatui::layout::Rect::new(0, 0, 100, 24);
        assert!(confirmation_visible(&request, area));
        assert!(!confirmation_visible(
            &request,
            ratatui::layout::Rect::new(0, 0, 20, 8)
        ));
        request.context = Some("long-context-".repeat(300));
        assert!(!confirmation_visible(&request, area));
        let mut state = State::new(Request::default());
        state.pending = Some(request);
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &state)).unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("Execution disabled"));
    }
    #[test]
    fn a_typed_vm_apply_confirms_its_file_and_a_dry_run_returns_to_a_clean_list() {
        let mut state = State::new(Request::default());
        let selected = state.request.profile.clone();
        assert!(selected.is_some());
        // The selected profile is the target; the definition must name it.
        let request = state.view("vm apply --file work.yaml").unwrap();
        assert!(request.mutates() && request.yes && request.profile == selected);
        // Wide enough that no line of the text is wrapped.
        let text = confirmation(&request, 400).join("\n");
        for line in [
            "Confirm vm apply",
            "Definition file: \"work.yaml\"",
            "settings the file omits return to their defaults",
            "The VM is not started or stopped.",
        ] {
            assert!(text.contains(line), "{line}: {text}");
        }
        assert!(text.contains(&format!("Profile: {:?}", selected.as_deref().unwrap())));
        assert!(confirmation_visible(
            &request,
            ratatui::layout::Rect::new(0, 0, 100, 24)
        ));
        assert!(state.request.file.is_none());
        // That of a service says more and still fits.
        let mut service = request.clone();
        service.service = true;
        assert!(confirmation(&service, 400).join("\n").contains("every file written outside the data disk is lost"));
        assert!(confirmation_visible(
            &service,
            ratatui::layout::Rect::new(0, 0, 80, 24)
        ));
        // --start says what is lost and what comes back, also for a name that
        // no list has shown yet.
        let start = state.view("vm apply --file work.yaml --start").unwrap();
        assert!(start.start && !start.service && !state.request.start);
        let text = confirmation(&start, 400).join("\n");
        assert!(text.contains("open connections end") && text.contains("Starts the service: yes"), "{text}");
        assert!(confirmation_visible(&start, ratatui::layout::Rect::new(0, 0, 80, 24)));

        // A dry run is a read. The list that Esc and the refresh return to
        // must not carry its arguments, which no list accepts.
        let dry_run = state.view("vm apply --file work.yaml --dry-run").unwrap();
        assert!(!dry_run.mutates() && dry_run.dry_run);
        assert_eq!(dry_run.file.as_deref(), Some("work.yaml"));
        assert_eq!(state.request.operation(), "vm list");
        assert!(state.request.file.is_none() && !state.request.dry_run);
        state.request.validate().unwrap();

        // The answer of the dry run is its result, shown as the detail,
        // which outlives the next refresh of the list.
        state.accept(Ok(serde_json::json!({"action":"none", "changes":[]})));
        assert!(
            state
                .detail
                .as_deref()
                .is_some_and(|text| text.contains("\"action\": \"none\""))
        );
        state.accept(Ok(serde_json::json!([{"name":"default", "state":"stopped"}])));
        assert!(state.detail.is_some() && state.message.is_empty());

        // No terminal input is a definition file.
        let refused = state.view("vm apply --file -").unwrap_err();
        assert_eq!(refused.code, "invalidRequest");
    }
    #[test]
    fn a_typed_vm_up_or_down_targets_its_workspace_and_not_the_selected_profile() {
        let mut state = State::new(Request::default());
        assert!(state.request.profile.is_some());
        let up = state.view("vm up --workspace /work/tree").unwrap();
        assert!(up.mutates() && up.yes && up.profile.is_none());
        assert_eq!(up.workspace.as_deref(), Some("/work/tree"));
        let text = confirmation(&up, 400).join("\n");
        for line in ["Confirm vm up", "Workspace: \"/work/tree\"", "its git directory read-only"] {
            assert!(text.contains(line), "{line}: {text}");
        }
        assert!(!text.contains("Profile:"), "{text}");
        let purge = state.view("vm down --workspace /work/tree --purge").unwrap();
        assert!(purge.purge && purge.profile.is_none());
        assert!(confirmation(&purge, 400).join("\n").contains("permanently delete its profile"));
        // The confirmation frame is red for an impact that names a deletion.
        assert!(purge.impact().to_lowercase().contains("delete"));
        assert!(!up.impact().to_lowercase().contains("delete"), "{}", up.impact());
        let refused = state.view("vm up --workspace work/tree").unwrap_err();
        assert_eq!(refused.message, "--workspace must be an absolute path");
    }
    #[test]
    fn a_profile_detail_reads_as_fields_with_the_keys_that_act_on_it() {
        let mut state = State::new(Request::default());
        state.view("vm").unwrap();
        state.accept(Ok(serde_json::json!([{"name": "work", "state": "running",
            "dockerStatus": "ready", "cpus": 4, "memoryMiB": 8192, "diskGiB": 80}])));
        assert!(state.enter().unwrap().is_none());
        let detail = state.detail.clone().unwrap();
        // Text values without JSON quotes; the keys are hints, not text.
        assert_eq!(detail, "Profile: work\nVM: running\nDocker: ready\nCPU: 4\nMemory: 8192 MiB\nDisk: 80 GiB");
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &state)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
        for marker in ["Profile work", "<Esc> back", "<s> start/repair", "<t> stop", "<c> settings", "VM: running"] {
            assert!(text.contains(marker), "{marker}: {text}");
        }
        assert!(!text.contains('"'), "{text}");
        // Field names stand out and a known state takes its color.
        let at = |needle: &str, offset: usize| {
            let start = text.find(needle).unwrap() + offset;
            let index = text[..start].chars().count();
            let width = usize::from(buffer.area.width);
            buffer[((index % width) as u16, (index / width) as u16)].clone()
        };
        assert_eq!(at("Memory:", 0).fg, crate::tui_detail::key_style().fg.unwrap());
        assert_eq!(at("VM: running", 4).fg, Color::Green);
    }
    #[test]
    fn a_profile_detail_shows_what_each_refresh_of_the_list_read() {
        let row = |vm: &str, docker: &str| {
            serde_json::json!({"name": "default", "state": vm, "dockerStatus": docker,
                "cpus": 4, "memoryMiB": 4096, "diskGiB": 60})
        };
        let detail = |vm: &str, docker: &str, memory: u32| {
            format!(
                "Profile: default\nVM: {vm}\nDocker: {docker}\nCPU: 4\nMemory: {memory} MiB\nDisk: 60 GiB"
            )
        };
        let other = serde_json::json!({"name": "work", "state": "stopped",
            "dockerStatus": "unavailable", "cpus": 2, "memoryMiB": 2048, "diskGiB": 40});
        // The detail of a stopped profile is open while its VM starts.
        let mut state = State::new(Request::default());
        state.view("vm").unwrap();
        state.accept(Ok(serde_json::json!([
            row("stopped", "unavailable"),
            other.clone()
        ])));
        assert!(state.enter().unwrap().is_none());
        assert_eq!(state.detail, Some(detail("stopped", "unavailable", 4096)));
        assert!(state.detail_follows_rows() && state.may_refresh_in_background());
        state.scroll = 1;
        // Each list that arrives makes the detail again from the same row,
        // wherever the row is in the list.
        for (vm, docker) in [
            ("starting", "unavailable"),
            ("running", "preparing"),
            ("running", "ready"),
        ] {
            state.accept(Ok(serde_json::json!([other.clone(), row(vm, docker)])));
            assert_eq!(state.detail, Some(detail(vm, docker, 4096)));
            assert!(state.detail_follows_rows());
        }
        assert_eq!(state.scroll, 1, "a refresh keeps the place in the detail");
        let mut resized = row("running", "ready");
        resized["memoryMiB"] = 8192.into();
        state.accept(Ok(serde_json::json!([resized, other.clone()])));
        assert_eq!(state.detail, Some(detail("running", "ready", 8192)));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
        let screen = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>,
                      state: &State| {
            terminal.draw(|frame| draw(frame, state)).unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let title = if CURRENT == Platform::LinuxHost { "Service default" } else { "Profile default" };
        let text = screen(&mut terminal, &state);
        assert!(
            text.contains(title)
                && text.contains("VM: running")
                && text.contains("Docker: ready"),
            "{text}"
        );
        assert!(!text.contains("[stale]"), "{text}");

        // A refresh that fails keeps the detail, whose title says it is stale.
        state.accept(Err(Failure::new(
            "profileUnavailable",
            "cannot read the state file",
        )));
        assert_eq!(state.detail, Some(detail("running", "ready", 8192)));
        assert!(state.detail_follows_rows() && state.may_refresh_in_background());
        assert!(screen(&mut terminal, &state).contains(&format!("{title} [stale]")));
        // The next list is made again whole: the memory read before is gone.
        state.accept(Ok(serde_json::json!([
            row("stopping", "unavailable"),
            other.clone()
        ])));
        assert_eq!(state.detail, Some(detail("stopping", "unavailable", 4096)));

        // A profile that is no longer listed, such as one deleted elsewhere:
        // the detail says so above what was read last, and stops following,
        // because no refresh selects a row again and its keys act on none.
        state.accept(Ok(serde_json::json!([other.clone()])));
        let gone = format!("{ROW_GONE}\n\n{}", detail("stopping", "unavailable", 4096));
        assert_eq!(state.detail.as_deref(), Some(gone.as_str()));
        assert!(state.selected().is_none());
        assert!(!state.detail_follows_rows() && !state.may_refresh_in_background());
        state.accept(Ok(serde_json::json!([
            row("stopped", "unavailable"),
            other
        ])));
        assert_eq!(state.detail.as_deref(), Some(gone.as_str()));
        assert!(state.selected().is_none());
    }
    #[test]
    fn only_a_detail_made_of_a_row_follows_the_list() {
        let stopped = serde_json::json!({"name": "default", "state": "stopped",
            "dockerStatus": "unavailable", "cpus": 4, "memoryMiB": 4096, "diskGiB": 60});
        let mut running = stopped.clone();
        running["state"] = "running".into();
        let mut state = State::new(Request::default());
        state.view("vm").unwrap();
        state.accept(Ok(serde_json::json!([stopped.clone()])));
        assert!(state.enter().unwrap().is_none());
        // An answer that replaces it, such as the dry run of vm apply, is a
        // result of its own: the list leaves it as it is, and it stops the
        // periodic refresh as every such detail does.
        state.accept(Ok(serde_json::json!({"action": "none", "changes": []})));
        let answer = state.detail.clone().unwrap();
        assert!(!state.detail_follows_rows() && !state.may_refresh_in_background());
        state.accept(Ok(serde_json::json!([running.clone()])));
        assert_eq!(state.detail.as_deref(), Some(answer.as_str()));
        // A log that a stream appends to it is no row detail either.
        assert!(state.enter().unwrap().is_none());
        state.accept(Ok(serde_json::json!({"type": "log", "text": "booting\n"})));
        assert!(!state.detail_follows_rows());
        // Esc closes the detail: the list that arrives opens none.
        assert!(state.enter().unwrap().is_none());
        assert!(state.detail_follows_rows());
        state.detail = None;
        assert!(!state.detail_follows_rows() && state.may_refresh_in_background());
        state.accept(Ok(serde_json::json!([stopped])));
        assert!(state.detail.is_none());
        // What waits for the user stops the refresh, whatever the detail.
        assert!(state.enter().unwrap().is_none());
        state.input = Some(('/', String::new()));
        assert!(!state.may_refresh_in_background());
        state.input = None;
        state.loading = true;
        assert!(!state.may_refresh_in_background());
        state.loading = false;

        // The detail of an image follows its row in the same way, and so
        // does a profile reopened from the picker that covered it.
        let mut images = State::new(Request::default());
        images.view("docker images list").unwrap();
        let image = |size: u64| serde_json::json!({"ID": "sha256:a", "Repository": "web", "Tag": "1", "Size": size});
        images.accept(Ok(serde_json::json!([image(10)])));
        assert!(images.enter().unwrap().is_none());
        images.accept(Ok(serde_json::json!([image(20)])));
        assert!(images.detail.as_deref().unwrap().contains("\"Size\": 20"));
        assert!(images.detail_follows_rows());
        state.open_picker();
        assert!(state.detail.is_none());
        assert!(state.cancel_picker());
        assert!(state.detail_follows_rows());
        state.accept(Ok(serde_json::json!([running])));
        assert!(state.detail.as_deref().unwrap().contains("VM: running"));
    }
    #[test]
    fn messages_break_between_words_and_keep_their_styles() {
        let text = |lines: &[Line]| -> Vec<String> {
            lines
                .iter()
                .map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect())
                .collect()
        };
        let plain = |text: &str, width| wrap_words(Line::raw(text.to_owned()), width);
        assert_eq!(text(&plain("aaa bbb cccc dddddddddddd", 10)), ["aaa bbb", "cccc", "dddddddddd", "dd"]);
        assert_eq!(text(&plain("exactly ten", 11)), ["exactly ten"]);
        assert_eq!(text(&plain("", 10)), [""]);
        // Wide characters count two columns and are never split.
        assert_eq!(text(&plain("작업 상태", 6)), ["작업", "상태"]);
        assert_eq!(text(&plain("ab", 1)), ["a", "b"]);
        let styled = Line::from(vec![
            Span::styled("✗ Cannot reach", theme::level(Level::Error)),
            Span::styled(" — e selects another context", theme::dim()),
        ]);
        let lines = wrap_words(styled, 20);
        assert_eq!(text(&lines), ["✗ Cannot reach — e", "selects another", "context"]);
        assert_eq!(lines[0].spans[0].style, theme::level(Level::Error));
        assert_eq!(lines[1].spans[0].style, theme::dim());
        // On screen, the message's second line starts with a whole word.
        let mut state = State::new(Request::default());
        state.workspace = Workspace::Kubernetes;
        state.fail(Failure::new("cliError", "kubectl exited exit status: 1: The connection to the server 127.0.0.1:63621 was refused - did you specify the right host or port?\n"));
        let rendered = message_lines(&state, 132);
        assert_eq!(rendered.len(), 2);
        assert_eq!(text(&rendered)[1], "another context (! details)");
        assert!(text(&rendered)[0].ends_with("; e selects"), "{:?}", text(&rendered));
    }
    #[test]
    fn workspaces_differ_in_tab_text_and_color_and_keys_stand_out() {
        let render = |state: &State, width: u16| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
            terminal.draw(|frame| draw(frame, state)).unwrap();
            terminal.backend().buffer().clone()
        };
        let find = |buffer: &ratatui::buffer::Buffer, text: &str| {
            let width = usize::from(buffer.area.width);
            let cells: Vec<&str> = buffer.content().iter().map(|cell| cell.symbol()).collect();
            let chars: Vec<String> = text.chars().map(String::from).collect();
            let start = (0..cells.len())
                .find(|&i| chars.iter().enumerate().all(|(n, c)| cells.get(i + n) == Some(&c.as_str())))
                .unwrap_or_else(|| panic!("{text} not on screen"));
            buffer[((start % width) as u16, (start / width) as u16)].clone()
        };
        let mut containers = State::new(Request::default());
        containers.native = Some(crate::native::parse("ps", &containers).unwrap());
        let mut kubernetes = State::new(Request::default());
        kubernetes.workspace = Workspace::Kubernetes;
        kubernetes.request.context = Some("dev".into());
        kubernetes.native = Some(crate::native::parse("get pods", &kubernetes).unwrap());
        for width in [80, 160] {
            for (state, active, inactive) in [
                (&containers, "[Containers]", "[Kubernetes]"),
                (&kubernetes, "[Kubernetes]", "[Containers]"),
            ] {
                let accent = theme::accent(state.workspace);
                let buffer = render(state, width);
                let text: String = buffer.content().iter().map(|cell| cell.symbol()).collect();
                assert!(!text.contains(inactive), "{text}");
                let tab = find(&buffer, active);
                assert_eq!(tab.bg, accent, "{tab:?}");
                // The frame of the view and the keys take the same color.
                assert_eq!(find(&buffer, "┌").fg, accent);
                // The row count in the title keeps the text color, not the pale border.
                let count = format!("[{}]", state.rows().len());
                assert_eq!(find(&buffer, &count).fg, Color::Reset);
                assert_eq!(find(&buffer, "<:>").bg, accent);
                assert!(text.contains("<Tab> switch") && text.contains("<?> help"), "{text}");
            }
        }
        assert_ne!(
            find(&render(&containers, 80), "┌").fg,
            find(&render(&kubernetes, 80), "┌").fg
        );
        // A failure is marked by its icon as well as its color.
        containers.fail(Failure::new("cliError", "docker exited exit status: 1: Error response from daemon: No such container: web"));
        let buffer = render(&containers, 80);
        let icon = find(&buffer, "✗ No such container: web");
        assert_eq!(icon.fg, Color::Red);
        // The command prompt opens above the view and shows the cursor.
        containers.input = Some((':', "get po".into()));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| draw(frame, &containers)).unwrap();
        let text: String = terminal.backend().buffer().content().iter().map(|cell| cell.symbol()).collect();
        assert!(text.contains(" Command ") && text.contains(":get po"), "{text}");
        let cursor = terminal.get_cursor_position().unwrap();
        assert_eq!(terminal.backend().buffer()[(cursor.x - 1, cursor.y)].symbol(), "o");
        // Help covers the view and names every group of keys.
        containers.input = None;
        containers.help = true;
        let text: String = render(&containers, 80).content().iter().map(|cell| cell.symbol()).collect();
        for marker in ["GENERAL", "Commands:", "<Esc> close help", " help "] {
            assert!(text.contains(marker), "{marker}: {text}");
        }
        // The message area always keeps two rows, which leaves one row less
        // of help than a one-row message did.
        containers.move_by(41);
        assert_eq!(containers.scroll, 41);
        let text: String = render(&containers, 80).content().iter().map(|cell| cell.symbol()).collect();
        assert!(!text.contains("GENERAL") && text.contains("INTERNAL TERMINAL"), "{text}");
        // A detail that arrives replaces the help.
        containers.accept(Ok(serde_json::json!({"yaml": "kind: Pod"})));
        assert!(!containers.help && containers.detail.as_deref() == Some("kind: Pod"));
    }
    #[test]
    fn the_command_prompt_dims_its_completion_after_the_cursor_and_tab_takes_it() {
        let render = |state: &State| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
            terminal.draw(|frame| draw(frame, state)).unwrap();
            let cursor = terminal.get_cursor_position().unwrap();
            (terminal.backend().buffer().clone(), cursor)
        };
        let row = |buffer: &ratatui::buffer::Buffer, y: u16| -> String {
            (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect()
        };
        let mut state = State::new(Request::default());
        state.native = Some(crate::native::parse("ps", &state).unwrap());
        state.input = Some((':', "ima".into()));
        let (buffer, cursor) = render(&state);
        assert!(row(&buffer, cursor.y).contains(":images"), "{}", row(&buffer, cursor.y));
        assert!(row(&buffer, cursor.y - 1).contains("Tab completes"), "{}", row(&buffer, cursor.y - 1));
        // The typed text ends at the cursor; the completion starts there, dimmed.
        let typed = &buffer[(cursor.x - 1, cursor.y)];
        assert_eq!(typed.symbol(), "a");
        assert_ne!(typed.fg, Color::DarkGray);
        for (offset, symbol) in ["g", "e", "s"].into_iter().enumerate() {
            let cell = &buffer[(cursor.x + offset as u16, cursor.y)];
            assert_eq!((cell.symbol(), cell.fg), (symbol, Color::DarkGray), "{offset}");
        }
        assert_eq!(buffer[(cursor.x + 3, cursor.y)].symbol(), " ");
        // Tab takes it as typed text: the cursor moves past it, and a complete
        // command that nothing extends shows no completion.
        state.complete_input();
        assert_eq!(state.input, Some((':', "images".into())));
        let (buffer, after) = render(&state);
        assert_eq!((after.x, after.y), (cursor.x + 3, cursor.y));
        assert_eq!(buffer[(after.x - 1, after.y)].symbol(), "s");
        assert_eq!(buffer[(after.x, after.y)].symbol(), " ");
        // Without a completion, Tab changes nothing; Up still recalls history.
        state.complete_input();
        assert_eq!(state.input, Some((':', "images".into())));
        state.history = vec!["ps -a".into()];
        state.recall_command(true);
        assert_eq!(state.input, Some((':', "ps -a".into())));
        // The filter prompt has no completion.
        state.input = Some(('/', "p".into()));
        assert_eq!(state.completion(), None);
        state.complete_input();
        assert_eq!(state.input, Some(('/', "p".into())));
        let (buffer, cursor) = render(&state);
        assert_eq!(buffer[(cursor.x - 1, cursor.y)].symbol(), "p");
        assert_eq!(buffer[(cursor.x, cursor.y)].symbol(), " ");
        // Wide characters: the cursor follows the display width of the typed
        // text, and the completion from history starts at it.
        let mut kubernetes = State::new(Request::default());
        kubernetes.workspace = Workspace::Kubernetes;
        kubernetes.native = Some(crate::native::parse("get pods", &kubernetes).unwrap());
        kubernetes.history = vec!["get pods -l app=작업".into()];
        kubernetes.input = Some((':', "get pods -l app=작".into()));
        let (buffer, cursor) = render(&kubernetes);
        // A wide character takes two cells; the second is left blank.
        assert!(row(&buffer, cursor.y).contains(":get pods -l app=작"), "{}", row(&buffer, cursor.y));
        assert_eq!(buffer[(cursor.x - 2, cursor.y)].symbol(), "작");
        let cell = &buffer[(cursor.x, cursor.y)];
        assert_eq!((cell.symbol(), cell.fg), ("업", Color::DarkGray));
        kubernetes.complete_input();
        assert_eq!(kubernetes.input, Some((':', "get pods -l app=작업".into())));
    }
    #[test]
    fn the_clusters_kinds_complete_only_for_the_context_they_were_looked_up_for() {
        use crate::cluster_kinds::{Listing, Target};
        let mut state = State::new(Request::default());
        state.workspace = Workspace::Kubernetes;
        state.request.context = Some("old-cluster".into());
        state.request.kubeconfig = Some("/fixture/config".into());
        state.input = Some((':', "get iss".into()));
        assert_eq!(state.completion(), None);
        let ticket = state.cluster_kinds.begin(Target::of(&state.request));
        // While the lookup runs, the built-in kinds still complete.
        state.input = Some((':', "get dep".into()));
        assert_eq!(state.completion().as_deref(), Some("loyments"));
        let kinds = crate::cluster_kinds::words(b"issuers.cert-manager.io\ndeployments.apps\n").unwrap();
        assert!(state.cluster_kinds.finish(ticket, Listing::complete(kinds)));
        state.input = Some((':', "get iss".into()));
        assert_eq!(state.completion().as_deref(), Some("uers"));
        state.complete_input();
        assert_eq!(state.input, Some((':', "get issuers".into())));
        // Another context or kubeconfig never gets them, even before the
        // TUI loop stops the lookup or forgets its kinds.
        state.input = Some((':', "get iss".into()));
        for (context, config) in [("new-cluster", "/fixture/config"), ("old-cluster", "/fixture/other")] {
            state.request.context = Some(context.into());
            state.request.kubeconfig = Some(config.into());
            assert_eq!(state.completion(), None, "{context} {config}");
        }
        state.request.kubeconfig = Some("/fixture/config".into());
        assert_eq!(state.completion().as_deref(), Some("uers"));
    }
    #[test]
    fn the_prompt_border_says_why_get_completes_only_built_in_kinds() {
        use crate::cluster_kinds::{Listing, Target};
        let screen = |state: &State| -> Vec<String> {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 32)).unwrap();
            terminal.draw(|frame| draw(frame, state)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.height)
                .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect())
                .collect()
        };
        let stderr = "Error from server (Forbidden): the server does not allow this method on the requested resource";
        let raw = format!("kubectl exited exit status: 1: {stderr}");
        let hint = "! get completes built-in kinds only: The server does not allow this method on the requested resource";
        let mut state = State::new(Request::default());
        state.workspace = Workspace::Kubernetes;
        state.request.context = Some("old-cluster".into());
        state.native = Some(crate::native::parse("get pods", &state).unwrap());
        // A message the user's own command left stays where it is.
        state.fail(Failure::new("cliError", "kubectl exited 1: pods is forbidden"));
        let message = state.message.clone();
        let ticket = state.cluster_kinds.begin(Target::of(&state.request));
        assert!(state.cluster_kinds.finish(ticket, Listing::failed(Failure::new("cliError", &raw))));
        state.input = Some((':', "get ".into()));
        let lines = screen(&state);
        let border = lines.iter().position(|line| line.contains(&hint)).unwrap_or_else(|| panic!("{lines:#?}"));
        // The bottom border of the prompt, right under the typed command.
        assert!(lines[border - 1].contains(":get pods"), "{lines:#?}");
        assert!(lines[border - 2].contains(" Command "), "{lines:#?}");
        assert_eq!(state.message, message);
        assert!(lines.iter().any(|line| line.contains(&message)), "{lines:#?}");
        // Only Kubernetes commands of the state whose lookup failed show it.
        for typed in ["docker ps", ""] {
            state.input = Some((':', typed.into()));
            let shown = screen(&state).iter().any(|line| line.contains(&hint));
            assert_eq!(shown, typed.is_empty(), "{typed:?}");
        }
        // The diagnostics view keeps kubectl's own words whole.
        state.input = None;
        state.show_operation = true;
        let lines = screen(&state);
        let heading = lines
            .iter()
            .position(|line| line.contains("Kinds lookup failed (cliError); get completes built-in kinds only"))
            .unwrap_or_else(|| panic!("{lines:#?}"));
        assert!(lines[heading + 1].contains(&raw), "{lines:#?}");
        state.show_operation = false;
        state.input = Some(('/', "get".into()));
        assert!(!screen(&state).iter().any(|line| line.contains("built-in kinds only")));
        state.input = Some((':', "get ".into()));
        state.request.context = Some("new-cluster".into());
        assert!(!screen(&state).iter().any(|line| line.contains("built-in kinds only")));
        state.request.context = Some("old-cluster".into());
        // While the next prompt retries, the reason stays; success clears it.
        let retry = state.cluster_kinds.begin(Target::of(&state.request));
        assert!(screen(&state).iter().any(|line| line.contains(&hint)));
        assert!(state.cluster_kinds.finish(retry, Listing::complete(Vec::new())));
        assert!(!screen(&state).iter().any(|line| line.contains("built-in kinds only")));
        let mut containers = State::new(Request::default());
        containers.native = Some(crate::native::parse("ps", &containers).unwrap());
        let ticket = containers.cluster_kinds.begin(Target::of(&containers.request));
        assert!(containers.cluster_kinds.finish(ticket, Listing::failed(Failure::new("cliError", &raw))));
        containers.input = Some((':', "kubectl get ".into()));
        assert!(!screen(&containers).iter().any(|line| line.contains("built-in kinds only")));
    }
    #[test]
    fn a_partial_lookup_completes_what_kubectl_listed_and_names_the_missing_group_at_120_columns() {
        use crate::cluster_kinds::{Listing, Target};
        let mut state = State::new(Request::default());
        state.workspace = Workspace::Kubernetes;
        state.request.context = Some("old-cluster".into());
        state.native = Some(crate::native::parse("get pods", &state).unwrap());
        let ticket = state.cluster_kinds.begin(Target::of(&state.request));
        let stderr = "E1015 16:03:48.475341   15898 memcache.go:403] \"Couldn't get resource list\" err=\"the server is currently unable to handle the request\" groupVersion=\"metrics.k8s.io/v1beta1\"\nerror: unable to retrieve the complete list of server APIs: metrics.k8s.io/v1beta1: the server is currently unable to handle the request\n";
        let listing = Listing {
            words: crate::cluster_kinds::words(b"issuers.cert-manager.io\n").unwrap(),
            failure: Some(Failure::new("cliError", format!("kubectl exited exit status: 1: {stderr}"))),
        };
        assert!(state.cluster_kinds.finish(ticket, listing));
        state.input = Some((':', "get iss".into()));
        assert_eq!(state.completion().as_deref(), Some("uers"));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| draw(frame, &state)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let lines: Vec<String> = (0..buffer.area.height)
            .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect())
            .collect();
        // The group that did not answer is still on a terminal of 120 columns.
        let border = "! get completes only the kinds kubectl listed: These API groups could not be listed: metrics.k8s.io/v1beta1";
        let at = lines.iter().position(|line| line.contains(border)).unwrap_or_else(|| panic!("{lines:#?}"));
        assert!(lines[at - 1].contains(":get issuers"), "{lines:#?}");
        assert!(state.message.is_empty(), "{}", state.message);
    }
    #[test]
    fn a_failed_read_shows_its_summary_and_keeps_the_raw_failure_for_details() {
        let screen = |state: &State| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 32)).unwrap();
            terminal.draw(|frame| draw(frame, state)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..buffer.area.height)
                .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n")
        };
        let raw = "kubectl exited exit status: 1: E1015 01:17:26.408480   67207 memcache.go:381] \"Couldn't get current server API group list\" err=\"dial tcp 127.0.0.1:63621: connect: connection refused\"\nThe connection to the server 127.0.0.1:63621 was refused - did you specify the right host or port?\n";
        let mut state = State::new(Request::default());
        state.workspace = Workspace::Kubernetes;
        state.native = Some(crate::native::parse("get pods", &state).unwrap());
        state.accept(Ok(serde_json::json!([{"metadata":{"name":"api", "namespace":"work", "uid":"1"}}])));
        assert!(!screen(&state).contains("[stale]"));
        state.accept(Err(Failure::new("cliError", raw)));
        // The message is one sentence with the key that helps; the client
        // log lines and the failure code stay off the list screen.
        assert_eq!(
            state.message,
            "Cannot reach the Kubernetes API server at 127.0.0.1:63621: connection refused"
        );
        assert_eq!(state.message_level, Level::Error);
        let text = screen(&state);
        assert!(text.contains("Cannot reach the Kubernetes API server at 127.0.0.1:63621"), "{text}");
        assert!(text.contains("e selects another context") && text.contains("(! details)"), "{text}");
        assert!(!text.contains("cliError") && !text.contains("memcache.go"), "{text}");
        // The rows of the last good read stay and say that they may be old.
        assert!(text.contains("api") && text.contains("[stale]"), "{text}");
        assert_eq!(state.action("delete").unwrap_err().code, "staleData");
        // ! shows the failure as it was received.
        state.show_operation = true;
        let text = screen(&state);
        assert!(text.contains("Last error (cliError)") && text.contains("memcache.go:381"), "{text}");
        state.show_operation = false;
        // Another message replaces the summary, and a successful read clears
        // it; the failure itself stays for ! (see the next test).
        state.warn("Refresh before reading previous data");
        assert!(state.message_level == Level::Warning && state.message_hint.is_none());
        state.accept(Err(Failure::new("cliError", raw)));
        state.accept(Ok(serde_json::json!([])));
        assert!(state.message.is_empty() && state.message_hint.is_none());
        assert!(!screen(&state).contains("[stale]"));
    }
    // Rendered text of a state on a terminal of the given size.
    fn rendered(state: &State, width: u16, height: u16) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, state)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| (0..buffer.area.width).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect()
    }
    fn kubectl_refused() -> Failure {
        Failure::new("cliError", "kubectl exited exit status: 1: E1015 01:17:26.408480   67207 memcache.go:381] \"Couldn't get current server API group list\" err=\"dial tcp 127.0.0.1:63621: connect: connection refused\"\nThe connection to the server 127.0.0.1:63621 was refused - did you specify the right host or port?\n")
    }
    fn pods_view() -> State {
        let mut state = State::new(Request::default());
        state.workspace = Workspace::Kubernetes;
        state.native = Some(crate::native::parse("get pods", &state).unwrap());
        state
    }
    #[test]
    fn a_failure_stays_in_details_after_other_messages_and_a_good_read() {
        let title = "Cannot reach the Kubernetes API server at 127.0.0.1:63621: connection refused";
        let hint = "Check that the cluster is running; e selects another context";
        let details = |state: &mut State| {
            state.show_operation = true;
            let text = rendered(state, 160, 32).join("\n");
            state.show_operation = false;
            text
        };
        let mut state = pods_view();
        state.accept(Ok(serde_json::json!([{"metadata":{"name":"api", "namespace":"work", "uid":"1"}}])));
        state.accept(Err(kubectl_refused()));
        // While the message line shows it, ! names it the last error and
        // gives the whole summary before the raw text.
        let text = details(&mut state);
        assert!(text.contains("Last error (cliError)"), "{text}");
        assert!(text.contains(title) && text.contains(hint), "{text}");
        assert!(text.contains("memcache.go:381"), "{text}");
        // A warning replaces the message line, not the failure.
        state.warn("Refresh before reading previous data");
        assert!(state.last_error.is_some());
        let text = details(&mut state);
        assert!(text.contains("Earlier error (cliError)") && !text.contains("Last error"), "{text}");
        assert!(text.contains(title) && text.contains("memcache.go:381"), "{text}");
        // So does a notice.
        state.accept(Err(kubectl_refused()));
        state.notify("Copied");
        assert!(details(&mut state).contains("memcache.go:381"));
        // A read that succeeds clears the message line; ! still has the
        // failure, now as an earlier one.
        state.accept(Err(kubectl_refused()));
        state.accept(Ok(serde_json::json!([])));
        assert!(state.message.is_empty());
        let text = details(&mut state);
        assert!(text.contains("Earlier error (cliError)") && text.contains("memcache.go:381"), "{text}");
        // The details key is offered only while the message is the failure.
        assert!(!rendered(&state, 160, 32).join("\n").contains("(! details)"));
    }
    #[test]
    fn the_message_area_is_always_two_rows_so_the_list_does_not_move() {
        let bottom = |state: &State| {
            let lines = rendered(state, 100, 30);
            lines.iter().rposition(|line| line.starts_with('└')).unwrap_or_else(|| panic!("{lines:#?}"))
        };
        let mut state = pods_view();
        state.accept(Ok(serde_json::json!([{"metadata":{"name":"api", "namespace":"work", "uid":"1"}}])));
        assert_eq!(message_lines(&state, 100).len(), 2);
        let quiet = bottom(&state);
        state.notify("Copied");
        assert_eq!(message_lines(&state, 100).len(), 2);
        assert_eq!(bottom(&state), quiet);
        state.fail(Failure::new(
            "cliError",
            format!("kubectl exited exit status: 1: error: {}\n", "a long reason ".repeat(30)),
        ));
        assert_eq!(message_lines(&state, 100).len(), 2);
        assert_eq!(bottom(&state), quiet);
    }
    #[test]
    fn an_error_message_keeps_its_details_key_at_every_width() {
        let text = |line: &Line| -> String { line.spans.iter().map(|span| span.content.as_ref()).collect() };
        let long = Failure::new(
            "cliError",
            format!("kubectl exited exit status: 1: error: {}\n", "unexpected words ".repeat(20)),
        );
        let hint = "Check that the cluster is running; e selects another context";
        for failure in [kubectl_refused(), long] {
            for width in [20u16, 30, 45, 59, 60, 80, 100, 160] {
                let mut state = pods_view();
                state.fail(failure.clone());
                let lines = message_lines(&state, width);
                assert_eq!(lines.len(), 2, "{width}");
                for line in &lines {
                    assert!(line.width() <= usize::from(width), "{width}: {:?}", text(line));
                    assert!(!text(line).chars().any(char::is_control), "{width}");
                }
                let joined = format!("{} {}", text(&lines[0]), text(&lines[1]));
                assert!(text(&lines[0]).starts_with("✗ "), "{width}: {joined}");
                assert!(joined.trim_end().ends_with("(! details)"), "{width}: {joined}");
                // The hint is either whole or left out: ! has it in full.
                let words: String = joined.split_whitespace().collect::<Vec<_>>().join(" ");
                assert!(
                    words.contains(hint) || !words.contains("Check that"),
                    "{width}: {joined}"
                );
                // A title that does not fit is cut, and says so.
                if !words.contains(&state.message) {
                    assert!(joined.contains('…'), "{width}: {joined}");
                }
            }
        }
        // Where everything fits, the hint is shown.
        let mut state = pods_view();
        state.fail(kubectl_refused());
        let lines = message_lines(&state, 160);
        assert!(text(&lines[0]).contains(hint), "{:?}", text(&lines[0]));
    }
    #[test]
    fn an_empty_list_that_failed_to_refresh_is_marked_stale() {
        let mut state = pods_view();
        state.accept(Ok(serde_json::json!([])));
        assert!(!rendered(&state, 100, 30).join("\n").contains("[stale]"));
        state.accept(Err(kubectl_refused()));
        let text = rendered(&state, 100, 30).join("\n");
        assert!(text.contains("[0]") && text.contains("[stale]"), "{text}");
    }
    #[test]
    fn failed_refresh_blocks_actions_and_view_switch_clears_old_rows() {
        let mut state = State::new(Request::default());
        state.accept(Ok(serde_json::json!([{"name":"work"}])));
        state.accept(Err(Failure::new("connection", "disconnected")));
        assert_eq!(state.action("stop").unwrap_err().code, "staleData");
        state.view("containers").unwrap();
        assert!(state.rows().is_empty());
        assert!(!state.stale);
    }
    #[test]
    fn renders_small_terminal_and_filters_unicode_without_panicking() {
        let mut state = State::new(Request::try_parse_from(["hamn"]).unwrap());
        state.data = serde_json::json!([{"name":"작업", "State":"running"},{"name":"other", "State":"running"}]);
        state.filter = "작".into();
        assert_eq!(state.rows().len(), 1);
        state.move_by(100);
        assert_eq!(state.selected, Some(0));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 10)).unwrap();
        terminal.draw(|frame| draw(frame, &state)).unwrap();
        assert!(!clean("hello\x1b[2J").contains('\x1b'));
    }
}
