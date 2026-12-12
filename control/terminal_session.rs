use crate::{
    native::Invocation,
    terminal_io::{self, Replies},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout},
    widgets::Paragraph,
};
use std::{collections::VecDeque, io};
#[cfg(unix)]
use std::{
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    process::Stdio,
    sync::Arc,
};
#[cfg(unix)]
use tokio::{io::unix::AsyncFd, sync::mpsc};

const INPUT_LIMIT: usize = 4 * 1024 * 1024;
pub enum Event {
    Output(Vec<u8>),
    Exited(i32),
    Ended,
    InputProgress,
}
pub struct Session {
    pub id: u64,
    pub invocation: Invocation,
    pub parser: vt100::Parser<Replies>,
    pub exit: Option<i32>,
    #[cfg(unix)]
    child: tokio::process::Child,
    #[cfg(unix)]
    pid: libc::pid_t,
    #[cfg(unix)]
    exited: tokio::signal::unix::Signal,
    #[cfg(unix)]
    armed: bool,
    #[cfg(unix)]
    master: Arc<AsyncFd<OwnedFd>>,
    #[cfg(unix)]
    output: mpsc::Receiver<io::Result<Vec<u8>>>,
    #[cfg(unix)]
    reader: tokio::task::JoinHandle<()>,
    #[cfg(any(unix, windows))]
    ended: bool,
    #[cfg(windows)]
    windows: WindowsTerminal,
    // Without a Unix PTY or ConPTY no session can exist: `start` fails and
    // every terminal method is statically unreachable.
    #[cfg(not(any(unix, windows)))]
    never: std::convert::Infallible,
    input: VecDeque<u8>,
    input_closed: bool,
    input_error: Option<String>,
}
impl Session {
    pub fn summary(&self) -> String {
        session_summary(&self.invocation)
    }
    #[cfg(not(windows))]
    pub fn start(invocation: Invocation, width: u16, height: u16) -> io::Result<Self> {
        let mut command = invocation.command(false);
        let _input = match invocation.body.as_deref() {
            Some(body) => {
                let (file, path) = crate::command_input::attach(&mut command, body)?;
                command.args(["--filename", &path]);
                Some(file)
            }
            None => None,
        };
        Self::spawn(command, invocation, width, height)
    }
    /// Fails with `Unsupported`: the embedded terminal needs a Unix PTY.
    #[cfg(not(any(unix, windows)))]
    fn spawn(_: tokio::process::Command, _: Invocation, _: u16, _: u16) -> io::Result<Self> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "the embedded terminal is not supported on {}: it needs a Unix PTY",
                crate::platform::CURRENT.name()
            ),
        ))
    }
    #[cfg(unix)]
    fn spawn(
        mut command: tokio::process::Command,
        invocation: Invocation,
        width: u16,
        height: u16,
    ) -> io::Result<Self> {
        let (rows, cols) = (height.saturating_sub(3).max(1), width.max(1));
        let mut size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let (mut master, mut slave) = (-1, -1);
        if unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { OwnedFd::from_raw_fd(master) };
        let slave = unsafe { std::fs::File::from_raw_fd(slave) };
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        if unsafe { libc::fcntl(master.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) } != 0 {
            return Err(io::Error::last_os_error());
        }
        command
            .stdin(Stdio::from(slave.try_clone()?))
            .stdout(Stdio::from(slave.try_clone()?))
            .stderr(Stdio::from(slave));
        command.env("TERM", "xterm-256color").kill_on_drop(false);
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let exited = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::child())?;
        let master = Arc::new(AsyncFd::new(master)?);
        let child = command.spawn()?;
        let pid = child.id().expect("new PTY child has a PID") as libc::pid_t;
        let source = master.clone();
        let (sender, output) = mpsc::channel(64);
        let reader = tokio::spawn(async move {
            loop {
                let result = async {
                    let mut ready = source.readable().await?;
                    let mut bytes = vec![0; 8192];
                    let read = ready.try_io(|fd| {
                        let count = unsafe {
                            libc::read(fd.as_raw_fd(), bytes.as_mut_ptr().cast(), bytes.len())
                        };
                        if count < 0 {
                            Err(io::Error::last_os_error())
                        } else {
                            Ok(count as usize)
                        }
                    });
                    match read {
                        Ok(Ok(n)) => {
                            bytes.truncate(n);
                            Ok(Some(bytes))
                        }
                        Ok(Err(e)) => Err(e),
                        Err(_) => Ok(None),
                    }
                }
                .await;
                match result {
                    Ok(Some(bytes)) if bytes.is_empty() => return,
                    Ok(Some(bytes)) => {
                        if sender.send(Ok(bytes)).await.is_err() {
                            return;
                        }
                    }
                    Ok(None) => {}
                    Err(e) if e.raw_os_error() == Some(libc::EIO) => return,
                    Err(e) => {
                        let _ = sender.send(Err(e)).await;
                        return;
                    }
                }
            }
        });
        static SESSION_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Ok(Self {
            id: SESSION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            invocation,
            parser: vt100::Parser::new_with_callbacks(rows, cols, 10000, Replies::default()),
            exit: None,
            child,
            pid,
            exited,
            armed: true,
            master,
            output,
            reader,
            ended: false,
            input: VecDeque::new(),
            input_closed: false,
            input_error: None,
        })
    }
    #[cfg(unix)]
    pub async fn next(&mut self) -> io::Result<Event> {
        let pending_input = !self.input.is_empty() && !self.input_closed;
        tokio::select! {
            result = self.output.recv(), if !self.ended => match result {
                Some(bytes) => Ok(Event::Output(bytes?)),
                None => { self.ended = true; Ok(Event::Ended) },
            },
            result = wait_owned(&mut self.child, self.pid, &mut self.exited), if self.exit.is_none() => {
                use std::os::unix::process::ExitStatusExt;
                let status = result?;
                let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
                self.armed = false;
                self.exit = Some(code);
                self.close_input("CLI exited");
                Ok(Event::Exited(code))
            },
            result = flush_input(&self.master, &mut self.input), if pending_input => {
                if let Err(error) = result { self.close_input(&format!("PTY write failed: {error}")); }
                Ok(Event::InputProgress)
            },
            else => std::future::pending().await,
        }
    }
    #[cfg(any(unix, windows))]
    fn close_input(&mut self, reason: &str) {
        let queued = self.queued();
        if queued != 0 {
            self.input_error = Some(format!(
                "{reason}: {queued} queued input bytes were not delivered"
            ));
        }
        self.input.clear();
        #[cfg(windows)]
        {
            self.windows.in_flight = 0;
            self.windows.dropped_at_exit = 0;
        }
        self.input_closed = true;
    }
    /// Input bytes accepted and not yet known to be delivered: the queue, and
    /// on Windows the chunk a blocking write holds and the queue already
    /// reported at the exit while that write ran.
    fn queued(&self) -> usize {
        #[cfg(windows)]
        return self.input.len() + self.windows.in_flight + self.windows.dropped_at_exit;
        #[cfg(not(windows))]
        self.input.len()
    }
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.input_closed || bytes.len() > INPUT_LIMIT.saturating_sub(self.queued()) {
            let reason = if self.input_closed {
                "PTY input is closed"
            } else {
                "4 MiB input queue is full; wait and retry"
            };
            self.input_error = Some(format!("{reason}: {} new bytes were not sent", bytes.len()));
            return Err(io::Error::other(self.input_error.as_ref().unwrap().clone()));
        }
        self.input.extend(bytes);
        Ok(())
    }
    pub fn scroll_key(&mut self, key: KeyEvent) -> bool {
        if !matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
            || !(key.modifiers == KeyModifiers::SHIFT
                || (self.exit.is_some() && key.modifiers.is_empty()))
        {
            return false;
        }
        let screen = self.parser.screen_mut();
        let page = usize::from(screen.size().0.saturating_sub(1).max(1));
        let offset = if key.code == KeyCode::PageUp {
            screen.scrollback().saturating_add(page)
        } else {
            screen.scrollback().saturating_sub(page)
        };
        screen.set_scrollback(offset);
        true
    }
    pub fn input(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.parser.screen_mut().set_scrollback(0);
        self.write(bytes)
    }
    #[cfg(unix)]
    pub fn interrupt_input(&mut self) -> io::Result<()> {
        let pending = self.input.len();
        self.input.clear();
        let flushed = unsafe { libc::tcflush(self.master.as_raw_fd(), libc::TCIFLUSH) };
        self.input_error = Some(format!(
            "Interrupted: discarded {pending} queued bytes and pending terminal input"
        ));
        let signal = self.signal(libc::SIGINT);
        if let Err(error) = &signal {
            self.input_error = Some(format!(
                "Interrupt failed: {error}; {pending} queued bytes discarded"
            ));
        } else if flushed < 0 {
            self.input_error = Some(format!(
                "Interrupted; {pending} queued bytes discarded; terminal flush failed"
            ));
        }
        signal
    }
    #[cfg(unix)]
    pub fn resize(&mut self, width: u16, height: u16) -> io::Result<()> {
        let (rows, cols) = (height.saturating_sub(3).max(1), width.max(1));
        let size = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        if unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &size) } < 0 {
            return Err(io::Error::last_os_error());
        }
        self.parser.screen_mut().set_size(rows, cols);
        Ok(())
    }
    #[cfg(unix)]
    pub fn signal(&mut self, signal: i32) -> io::Result<()> {
        if self.armed && unsafe { libc::kill(-self.pid, signal) } < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::ESRCH) {
                return Err(error);
            }
        }
        Ok(())
    }
    pub fn draw(&self, frame: &mut ratatui::Frame) {
        let areas = Layout::vertical([
            Constraint::Length(2),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(frame.area());
        use crate::tui_theme as theme;
        use ratatui::text::{Line, Span};
        let workspace = self.invocation.workspace;
        frame.render_widget(
            Paragraph::new(vec![
                Line::from(vec![
                    Span::styled(" Hamn ", ratatui::style::Style::default().add_modifier(ratatui::style::Modifier::BOLD | ratatui::style::Modifier::REVERSED)),
                    Span::raw(" "),
                    Span::styled(format!(" {} terminal ", self.invocation.program()), theme::badge(workspace)),
                ]),
                Line::from(vec![
                    Span::styled("Target: ", theme::label()),
                    Span::raw(crate::tui_state::clean(&self.invocation.target)),
                ]),
            ]),
            areas[0],
        );
        frame.render_widget(terminal_io::Screen(self.parser.screen()), areas[1]);
        let keys = |hints: &[theme::Hint]| -> Vec<Span<'static>> {
            hints
                .iter()
                .flat_map(|(key, label)| {
                    [Span::styled(format!("<{key}>"), theme::key(workspace)), Span::raw(format!(" {label}  "))]
                })
                .collect()
        };
        let mut status: Vec<Span> = Vec::new();
        if let Some(code) = self.exit {
            let level = if code == 0 { crate::tui_failure::Level::Info } else { crate::tui_failure::Level::Error };
            status.push(Span::styled(format!("Exit code {code}"), theme::level(level)));
            status.push(Span::styled(" · ", theme::dim()));
        }
        if let Some(error) = &self.input_error {
            status.push(Span::styled(crate::tui_state::clean(error), theme::level(crate::tui_failure::Level::Error)));
            status.push(Span::styled(" · ", theme::dim()));
        }
        match (self.exit, &self.input_error) {
            (Some(_), None) => status.extend(keys(&[("PgUp/PgDn", "scroll"), ("Enter/Esc", "returns to the resource list")])),
            (Some(_), Some(_)) => status.extend(keys(&[("Enter/Esc", "returns")])),
            (None, Some(_)) => status.extend(keys(&[("Ctrl+Alt+C", "interrupts")])),
            (None, None) => {
                status.push(Span::styled("Input to CLI  ", theme::dim()));
                status.extend(keys(&[
                    ("Ctrl+Alt+B", "browser"),
                    ("Ctrl+Alt+S", "sessions"),
                    ("Ctrl+Alt+C", "interrupt"),
                    ("Shift+PgUp/PgDn", "scroll"),
                ]));
            }
        }
        frame.render_widget(Paragraph::new(Line::from(status)), areas[2]);
        if !self.parser.screen().hide_cursor()
            && self.exit.is_none()
            && self.parser.screen().scrollback() == 0
        {
            let (row, col) = self.parser.screen().cursor_position();
            frame.set_cursor_position((areas[1].x + col, areas[1].y + row));
        }
    }
}
/// A transient, bounded label for known log/forward operands, never raw argv.
/// Skip consumed credential/connection values; unknown flag arity falls back to
/// the command name rather than risking an option value becoming a resource.
fn session_summary(invocation: &Invocation) -> String {
    use crate::preferences::Workspace;
    fn short(value: &str, limit: usize) -> String {
        let mut result: String = value.chars().take(limit).collect();
        if value.chars().count() > limit {
            result.push('…');
        }
        result
    }
    fn identifier(value: &str) -> bool {
        value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._/".contains(&b))
    }
    let workspace = invocation.workspace;
    let args = crate::native_flags::inspect(&invocation.args, workspace);
    let Some(index) = crate::native::command_index(&args, workspace) else {
        return invocation.program().into();
    };
    let mut command = args[index].as_str();
    let mut index = index + 1;
    if workspace == Workspace::Containers
        && command == "container"
        && args.get(index).is_some_and(|arg| arg == "logs")
    {
        command = "logs";
        index += 1;
    }
    let base = format!(
        "{} {}",
        invocation.program(),
        short(&crate::tui_state::clean(command), 32)
    );
    let forward = workspace == Workspace::Kubernetes && command == "port-forward";
    if command != "logs" && !forward {
        return base;
    }
    let takes_value = |flag: &str| {
        if workspace == Workspace::Kubernetes {
            crate::native_flags::takes_value_in(flag, workspace, command)
        } else {
            ["--since", "--until", "--tail", "-n"].contains(&flag)
        }
    };
    let mut operands = Vec::new();
    let mut container = None;
    let mut positional = false;
    while index < args.len() {
        let arg = args[index].as_str();
        index += 1;
        if arg == "--" && !positional {
            positional = true;
            continue;
        }
        if positional || !arg.starts_with('-') {
            operands.push(arg);
            continue;
        }
        let (flag, inline) = if let Some((flag, value)) = arg.split_once('=') {
            (flag, Some(value))
        } else if arg.len() > 2
            && !arg.starts_with("--")
            && arg.is_char_boundary(2)
            && takes_value(&arg[..2])
        {
            (&arg[..2], Some(&arg[2..]))
        } else {
            (arg, None)
        };
        if takes_value(flag) {
            let value = match inline {
                Some(value) => value,
                None => {
                    let Some(value) = args.get(index) else {
                        return base;
                    };
                    index += 1;
                    value.as_str()
                }
            };
            if workspace == Workspace::Kubernetes
                && ["-c", "--container"].contains(&flag)
                && identifier(value)
            {
                container = Some(value);
            }
        } else {
            let known_log_flag = command == "logs"
                && if workspace == Workspace::Kubernetes {
                    [
                        "--follow",
                        "-f",
                        "--previous",
                        "-p",
                        "--timestamps",
                        "--all-containers",
                        "--all-pods",
                        "--ignore-errors",
                        "--prefix",
                        "--insecure-skip-tls-verify-backend",
                    ]
                    .contains(&flag)
                } else {
                    ["--follow", "-f", "--timestamps", "-t", "--details"].contains(&flag)
                        || (flag.starts_with('-')
                            && !flag.starts_with("--")
                            && flag[1..].chars().all(|c| c == 'f' || c == 't'))
                };
            if !known_log_flag
                && !["--help", "-h"].contains(&flag)
                && !(workspace == Workspace::Kubernetes
                    && crate::native::KUBE_CONNECTION_FLAGS.contains(&flag))
            {
                return base;
            }
        }
    }
    let Some(resource) = operands.first().filter(|value| identifier(value)) else {
        return base;
    };
    if !forward && operands.len() != 1 {
        return base;
    }
    let mut label = format!("{base} {}", short(resource, 48));
    if forward {
        if operands.len() < 2
            || operands[1..].iter().any(|value| {
                value.is_empty()
                    || !value.bytes().any(|b| b.is_ascii_alphanumeric())
                    || value.bytes().filter(|b| *b == b':').count() > 1
                    || !value
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-:".contains(&b))
            })
        {
            return base;
        }
        for port in operands.iter().skip(1).take(3) {
            label.push(' ');
            label.push_str(&short(port, 20));
        }
        if operands.len() > 4 {
            label.push_str(&format!(" +{} ports", operands.len() - 4));
        }
    } else if let Some(container) = container {
        label.push_str(&format!(" container={}", short(container, 32)));
    }
    short(&label, 159)
}
// No session exists without a Unix PTY or ConPTY (`never`), so these cannot be called.
#[cfg(not(any(unix, windows)))]
impl Session {
    pub async fn next(&mut self) -> io::Result<Event> {
        match self.never {}
    }
    pub fn interrupt_input(&mut self) -> io::Result<()> {
        match self.never {}
    }
    pub fn resize(&mut self, _width: u16, _height: u16) -> io::Result<()> {
        match self.never {}
    }
    pub fn signal(&mut self, _signal: i32) -> io::Result<()> {
        match self.never {}
    }
}
/// `lpCommandLine` for `program` and `args`, quoted as Rust's std quotes
/// them (Rust 1.98.1 `library/std/src/sys/process/windows.rs`
/// `make_command_line`/`append_arg`), so the child's Microsoft C runtime or
/// Go parser reads back exactly `args`; no shell is involved. The program is
/// always quoted and must not contain `"` (`InvalidInput`). An argument is
/// quoted when empty or holding a space or tab; a `"` is escaped with the
/// backslashes before it doubled, and a quoted argument's trailing
/// backslashes are doubled. NUL is left to the caller to refuse.
#[cfg_attr(not(windows), allow(dead_code, reason = "only the Windows session spawns"))]
fn windows_command_line(program: &str, args: &[String]) -> io::Result<String> {
    if program.contains('"') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the program name contains a quote",
        ));
    }
    let mut line = format!("\"{program}\"");
    for arg in args {
        line.push(' ');
        let quote = arg.is_empty() || arg.contains([' ', '\t']);
        if quote {
            line.push('"');
        }
        let mut backslashes = 0;
        for c in arg.chars() {
            if c == '\\' {
                backslashes += 1;
            } else {
                if c == '"' {
                    line.extend(std::iter::repeat_n('\\', backslashes + 1));
                }
                backslashes = 0;
            }
            line.push(c);
        }
        if quote {
            line.extend(std::iter::repeat_n('\\', backslashes));
            line.push('"');
        }
    }
    Ok(line)
}

/// The Windows half of a [`Session`]: a ConPTY child and the blocking tasks
/// that wait on it.
///
/// Contract:
/// - Output is the pseudoconsole's stream. A pseudoconsole keeps its output
///   open after the child exits, so on exit the session closes the
///   `Conpty` (job ended, pseudoconsole closed) in a blocking task; the
///   trailing output is then read and its end is [`Event::Ended`]. A
///   failure of that close is an error from `next`.
/// - Input is written by one blocking task at a time, one chunk of at most
///   8 KiB; a chunk counts as queued until the write returns. A failed write
///   closes the input and reports every queued byte as not delivered. At the
///   exit the queue behind a write in progress is reported at once; if that
///   write then fails, its report counts its chunk and that queue together.
/// - `signal(SIGINT)` puts `0x03` before the queued input: the console turns
///   it into Ctrl-C for its processes unless the child turned processed
///   input off. A chunk already being written is not recalled. With the
///   input closed by a failed write while the child runs, it is
///   `BrokenPipe`; after the exit it does nothing.
///   `signal(SIGTERM)` ends the job; other signals are `InvalidInput`.
/// - The exit code is the leader's `u32` code as `i32`, so an NTSTATUS such
///   as `STATUS_CONTROL_C_EXIT` is negative.
/// - The command input file (`--filename`) is dropped after the job ends.
/// - Drop drops the output receiver first (the reader may be waiting for
///   room in it), then closes the `Conpty`, then drops the input file.
#[cfg(windows)]
struct WindowsTerminal {
    conpty: Option<crate::conpty::Conpty>,
    output: Option<tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>>,
    exit_wait: Option<tokio::task::JoinHandle<io::Result<u32>>>,
    /// The input pipe while no write holds it.
    writer: Option<std::fs::File>,
    writing: Option<tokio::task::JoinHandle<(std::fs::File, io::Result<()>)>>,
    in_flight: usize,
    /// The queue dropped and reported at the exit while a write ran; a later
    /// report of that write's failure includes it, so the last report holds
    /// every byte not delivered.
    dropped_at_exit: usize,
    closing: Option<tokio::task::JoinHandle<io::Result<()>>>,
    body: Option<crate::command_input::InputFile>,
}

/// Awaits the task in `slot` and empties it, in the same poll.
#[cfg(windows)]
async fn join<T>(slot: &mut Option<tokio::task::JoinHandle<T>>) -> io::Result<T> {
    let result = match slot.as_mut() {
        Some(task) => task.await,
        None => return std::future::pending().await,
    };
    *slot = None;
    result.map_err(io::Error::other)
}

#[cfg(windows)]
impl Session {
    /// Runs the invocation's program, found by Hamn's own spawn search
    /// ([`crate::native::rust_spawn_path`]), on a pseudoconsole. A program
    /// that is not found is `NotFound`, as `Command::new` reports it, and
    /// nothing runs.
    pub fn start(invocation: Invocation, width: u16, height: u16) -> io::Result<Self> {
        Self::start_with(invocation, width, height, crate::native::rust_spawn_path)
    }

    /// [`Session::start`] with the program search given: `resolve` maps the
    /// program name to its path, or `None` when it is not found.
    fn start_with(
        invocation: Invocation,
        width: u16,
        height: u16,
        resolve: impl Fn(&str) -> Option<std::path::PathBuf>,
    ) -> io::Result<Self> {
        let program = invocation.program();
        let found = resolve(program).ok_or_else(|| {
            // ERROR_FILE_NOT_FOUND, what CreateProcessW reports.
            io::Error::from_raw_os_error(2)
        })?;
        // A relative PATH entry gives a relative path; std's spawn resolves
        // it against the current directory, and so does this.
        let application = std::path::absolute(found)?;
        let mut args = invocation.args.clone();
        let body = match invocation.body.as_deref() {
            Some(body) => {
                // The Windows attach names a file and leaves the command as is.
                let mut unused = invocation.command(false);
                let (file, path) = crate::command_input::attach(&mut unused, body)?;
                args.extend(["--filename".to_string(), path]);
                Some(file)
            }
            None => None,
        };
        let line = windows_command_line(program, &args)?;
        Self::spawn_console(&application, &line, body, invocation, width, height)
    }

    fn spawn_console(
        application: &std::path::Path,
        command_line: &str,
        body: Option<crate::command_input::InputFile>,
        invocation: Invocation,
        width: u16,
        height: u16,
    ) -> io::Result<Self> {
        let (rows, cols) = (height.saturating_sub(3).max(1), width.max(1));
        // A child inherits "ignore Ctrl-C" from its parent, which a launcher
        // that made Hamn with CREATE_NEW_PROCESS_GROUP turned on; the console
        // then never delivers the `0x03` of `signal(SIGINT)` as Ctrl-C.
        // Hamn's own Ctrl-C handling (raw mode, tokio's handler) does not
        // depend on that flag (`SetConsoleCtrlHandler`, NULL handler).
        unsafe { windows_sys::Win32::System::Console::SetConsoleCtrlHandler(None, 0) };
        let mut conpty = crate::conpty::Conpty::spawn(application, command_line, cols, rows)?;
        let output = conpty.take_output();
        let writer = conpty.take_input();
        let waiter = conpty.exit_handle()?;
        let exit_wait = tokio::task::spawn_blocking(move || waiter.wait());
        static SESSION_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Ok(Self {
            id: SESSION_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            invocation,
            parser: vt100::Parser::new_with_callbacks(rows, cols, 10000, Replies::default()),
            exit: None,
            ended: false,
            windows: WindowsTerminal {
                conpty: Some(conpty),
                output,
                exit_wait: Some(exit_wait),
                writer,
                writing: None,
                in_flight: 0,
                dropped_at_exit: 0,
                closing: None,
                body,
            },
            input: VecDeque::new(),
            input_closed: false,
            input_error: None,
        })
    }

    pub async fn next(&mut self) -> io::Result<Event> {
        // EOF can arrive before the thread closing the console reports its
        // result. A caller may stop polling after Ended, so first observe
        // the exit, any outstanding write and the entire close operation.
        if !self.ended && self.exit.is_some() && self.windows.output.is_none()
            && self.windows.closing.is_none() && self.windows.writing.is_none()
        {
            self.ended = true;
            return Ok(Event::Ended);
        }
        if !self.input.is_empty() && !self.input_closed {
            self.start_write();
        }
        tokio::select! {
            result = async { self.windows.output.as_mut()?.recv().await }, if self.windows.output.is_some() => match result {
                Some(bytes) => Ok(Event::Output(bytes?)),
                None => { self.windows.output = None; Ok(Event::InputProgress) },
            },
            result = join(&mut self.windows.exit_wait), if self.windows.exit_wait.is_some() => {
                let code = result?? as i32;
                self.exit = Some(code);
                self.end_tree();
                // The queue is reported now, even if the session closes
                // before a write in progress returns. That write's chunk is
                // counted when it returns: what it wrote was delivered.
                let in_flight = std::mem::take(&mut self.windows.in_flight);
                let dropped = self.input.len();
                self.close_input("CLI exited");
                self.windows.in_flight = in_flight;
                if in_flight != 0 {
                    self.windows.dropped_at_exit = dropped;
                }
                Ok(Event::Exited(code))
            },
            result = join(&mut self.windows.writing), if self.windows.writing.is_some() => {
                let (file, written) = result?;
                self.finish_write(file, written);
                Ok(Event::InputProgress)
            },
            result = join(&mut self.windows.closing), if self.windows.closing.is_some() => {
                result??;
                Ok(Event::InputProgress)
            },
            else => std::future::pending().await,
        }
    }

    fn finish_write(&mut self, file: std::fs::File, written: io::Result<()>) {
        self.windows.writer = Some(file);
        match written {
            Ok(()) => {
                self.windows.in_flight = 0;
                // The queue behind this write was already reported at exit.
                self.windows.dropped_at_exit = 0;
            }
            Err(error) => self.close_input(&format!("PTY write failed: {error}")),
        }
    }

    /// Hands the first queued chunk to a blocking write, unless one runs.
    fn start_write(&mut self) {
        let Some(file) = self.windows.writer.take() else {
            return;
        };
        let count = self.input.len().min(8192);
        let chunk: Vec<u8> = self.input.drain(..count).collect();
        self.windows.in_flight = count;
        self.windows.writing = Some(tokio::task::spawn_blocking(move || {
            use std::io::Write;
            let written = (&file).write_all(&chunk);
            (file, written)
        }));
    }

    /// Ends the job and closes the pseudoconsole in a blocking task, then
    /// drops the command input file. Idempotent.
    fn end_tree(&mut self) {
        if let Some(mut conpty) = self.windows.conpty.take() {
            let body = self.windows.body.take();
            self.windows.closing = Some(tokio::task::spawn_blocking(move || {
                let closed = conpty.close();
                drop(body);
                closed
            }));
        }
    }

    pub fn interrupt_input(&mut self) -> io::Result<()> {
        let pending = self.input.len();
        self.input.clear();
        let signal = self.signal(libc::SIGINT);
        self.input_error = Some(match &signal {
            Ok(()) => format!("Interrupted: discarded {pending} queued bytes"),
            Err(error) => format!("Interrupt failed: {error}; {pending} queued bytes discarded"),
        });
        signal
    }

    pub fn resize(&mut self, width: u16, height: u16) -> io::Result<()> {
        let (rows, cols) = (height.saturating_sub(3).max(1), width.max(1));
        if let Some(conpty) = &self.windows.conpty {
            conpty.resize(cols, rows)?;
        }
        self.parser.screen_mut().set_size(rows, cols);
        Ok(())
    }

    pub fn signal(&mut self, signal: i32) -> io::Result<()> {
        match signal {
            libc::SIGINT => {
                if !self.input_closed {
                    self.input.push_front(0x03);
                } else if self.exit.is_none() {
                    // The input failed while the child runs: no way to deliver it.
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "PTY input is closed; Ctrl-C was not sent",
                    ));
                }
                Ok(())
            }
            libc::SIGTERM => {
                self.end_tree();
                Ok(())
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("signal {signal} has no Windows terminal equivalent"),
            )),
        }
    }
}

#[cfg(windows)]
impl Drop for Session {
    fn drop(&mut self) {
        self.windows.output = None;
        drop(self.windows.conpty.take());
        self.windows.body = None;
    }
}

// Each poll writes at most one bounded chunk. Queue advancement occurs in the
// same poll as write(), so cancelling next() cannot replay or lose written bytes.
#[cfg(unix)]
async fn flush_input(master: &AsyncFd<OwnedFd>, queue: &mut VecDeque<u8>) -> io::Result<()> {
    let mut ready = master.writable().await?;
    let result = ready.try_io(|fd| {
        let bytes = queue.as_slices().0;
        let count =
            unsafe { libc::write(fd.as_raw_fd(), bytes.as_ptr().cast(), bytes.len().min(8192)) };
        if count < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(count as usize)
        }
    });
    match result {
        Ok(Ok(0)) => Err(io::ErrorKind::WriteZero.into()),
        Ok(Ok(count)) => {
            queue.drain(..count);
            Ok(())
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Ok(()),
    }
}

// Keep the leader unreaped until its owned process group has been stopped;
// otherwise a reused PID could refer to an unrelated process during cleanup.
#[cfg(unix)]
fn has_exited(pid: libc::pid_t) -> io::Result<bool> {
    loop {
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        if unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        } < 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(error);
        }
        return Ok(unsafe { info.si_pid() } == pid);
    }
}
#[cfg(unix)]
fn kill_owned_group(pid: libc::pid_t) -> io::Result<()> {
    // The unreaped direct child reserves this PID/PGID throughout both calls.
    if unsafe { libc::kill(pid, libc::SIGKILL) } < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    if unsafe { libc::kill(-pid, libc::SIGKILL) } == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    #[cfg(target_os = "macos")]
    if error.raw_os_error() == Some(libc::EPERM) && has_exited(pid)? {
        let mut members = [0 as libc::pid_t; 2];
        let count = unsafe {
            libc::proc_listpgrppids(
                pid,
                members.as_mut_ptr().cast(),
                std::mem::size_of_val(&members) as libc::c_int,
            )
        };
        if count == 1 && members[0] == pid {
            return Ok(());
        }
    }
    if error.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(error)
    }
}
#[cfg(unix)]
async fn wait_owned(
    child: &mut tokio::process::Child,
    pid: libc::pid_t,
    exited: &mut tokio::signal::unix::Signal,
) -> io::Result<std::process::ExitStatus> {
    while !has_exited(pid)? {
        exited
            .recv()
            .await
            .ok_or_else(|| io::Error::other("PTY child exit stream closed"))?;
    }
    kill_owned_group(pid)?;
    child.wait().await
}
#[cfg(unix)]
impl Drop for Session {
    fn drop(&mut self) {
        self.reader.abort();
        if !self.armed {
            return;
        }
        if let Err(error) = kill_owned_group(self.pid) {
            eprintln!("hamn: cannot terminate terminal process group: {error}");
        }
        loop {
            if unsafe { libc::waitpid(self.pid, std::ptr::null_mut(), 0) } >= 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(libc::EINTR) {
                eprintln!("hamn: cannot reap terminal child: {error}");
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn session_labels_identify_resource_ports_and_container_without_credentials() {
        let mut state = crate::tui_state::State::new(Default::default());
        state.workspace = crate::preferences::Workspace::Kubernetes;
        for (input, expected) in [
            (
                "port-forward --token token-secret --namespace team pod/api 8080:80 9090:http",
                "kubectl port-forward pod/api 8080:80 9090:http",
            ),
            (
                "logs --token --container=token-secret pod/api -c sidecar --password password-secret --tail=200",
                "kubectl logs pod/api container=sidecar",
            ),
            (
                "logs -f --container=app pod/api --client-key /private/key",
                "kubectl logs pod/api container=app",
            ),
            ("logs pod/api --future-value secret-value", "kubectl logs"),
            ("exec pod/api -- sh -c secret-value", "kubectl exec"),
            (
                "port-forward pod/api -- :http",
                "kubectl port-forward pod/api :http",
            ),
        ] {
            let invocation = crate::native::parse(input, &state).unwrap();
            let original = invocation.args.clone();
            assert_eq!(session_summary(&invocation), expected, "{input}");
            assert_eq!(invocation.args, original, "labels must not rewrite argv");
        }
        state.workspace = crate::preferences::Workspace::Containers;
        for input in [
            "docker --context demo logs --tail 200 --since hidden-value web",
            "container logs -ft web",
        ] {
            assert_eq!(
                session_summary(&crate::native::parse(input, &state).unwrap()),
                "docker logs web"
            );
        }
    }
    #[test]
    fn session_labels_bound_untrusted_operands_and_omit_unsafe_values() {
        let mut state = crate::tui_state::State::new(Default::default());
        state.workspace = crate::preferences::Workspace::Kubernetes;
        let query = crate::native::parse(
            &format!(
                "port-forward pod/{} {}",
                "a".repeat(1024),
                vec!["8080:80"; 20].join(" ")
            ),
            &state,
        )
        .unwrap();
        let label = session_summary(&query);
        assert!(label.chars().count() <= 160, "{label}");
        assert!(
            label.contains("8080:80") && label.contains("+17 ports"),
            "{label}"
        );
        for input in [
            "logs 'pod/secret@example'",
            "port-forward pod/api '80:secret@example'",
            "logs pod/api --token",
            "logs -t secret-value",
        ] {
            let invocation = crate::native::parse(input, &state).unwrap();
            let label = session_summary(&invocation);
            assert!(
                !label.contains("secret") && !label.contains("pod/"),
                "{label}"
            );
        }
    }
    #[tokio::test]
    #[cfg(unix)]
    async fn scrollback_exposes_history_without_consuming_live_cli_keys() {
        let invocation =
            crate::native::parse("version", &crate::tui_state::State::new(Default::default()))
                .unwrap();
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", "i=0; while test $i -lt 40; do printf 'history-%02d\\n' $i; i=$((i+1)); done; printf INPUT_READY; read value; printf '\\nreceived:%s\\n' \"$value\";"]);
        let mut session = Session::spawn(command, invocation, 60, 12).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            while !session.parser.screen().contents().contains("INPUT_READY") {
                if let Event::Output(bytes) = session.next().await.unwrap() {
                    session.parser.process(&bytes);
                }
            }
            let page_up = KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE);
            assert!(!session.scroll_key(page_up)); // A running pager still receives its own PgUp.
            assert!(!session.scroll_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::ALT)));
            let shifted = KeyEvent::new(KeyCode::PageUp, KeyModifiers::SHIFT);
            for _ in 0..10 {
                assert!(session.scroll_key(shifted));
            }
            assert!(session.parser.screen().contents().contains("history-00"));
            assert!(session.parser.screen().scrollback() > 0);
            session.input(b"accepted\r").unwrap();
            assert_eq!(session.parser.screen().scrollback(), 0);
            loop {
                match session.next().await.unwrap() {
                    Event::Output(bytes) => session.parser.process(&bytes),
                    Event::Exited(code) => {
                        assert_eq!(code, 0);
                        if session.ended {
                            break;
                        }
                    }
                    Event::Ended if session.exit.is_some() => break,
                    Event::Ended | Event::InputProgress => {}
                }
            }
            assert!(
                session
                    .parser
                    .screen()
                    .contents()
                    .contains("received:accepted")
            );
            for _ in 0..10 {
                assert!(session.scroll_key(page_up));
            }
            assert!(session.parser.screen().contents().contains("history-00"));
            for _ in 0..10 {
                assert!(session.scroll_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE)));
            }
            assert_eq!(session.parser.screen().scrollback(), 0);
            assert!(
                session
                    .parser
                    .screen()
                    .contents()
                    .contains("received:accepted")
            );
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    #[cfg(unix)]
    async fn real_pty_preserves_input_resize_stderr_and_exit_status() {
        let state = crate::tui_state::State::new(Default::default());
        let invocation = crate::native::parse("version", &state).unwrap();
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-c", "test -t 0 && test -t 1 && test -t 2 || exit 90; printf ready; read value; printf 'input:%s\n' \"$value\"; stty size; printf stderr-marker >&2; exit 7"]);
        let mut session = Session::spawn(command, invocation, 80, 24).unwrap();
        let mut output = Vec::new();
        let mut sent = false;
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                match session.next().await.unwrap() {
                    Event::Output(bytes) => {
                        output.extend(bytes);
                        if !sent && String::from_utf8_lossy(&output).contains("ready") {
                            session.resize(100, 33).unwrap();
                            session.write(b"hello\r").unwrap();
                            sent = true;
                        }
                    }
                    Event::Exited(code) => {
                        assert_eq!(code, 7);
                        if session.ended {
                            break;
                        }
                    }
                    Event::Ended if session.exit.is_some() => break,
                    Event::Ended | Event::InputProgress => {}
                }
            }
        })
        .await
        .unwrap();
        let text = String::from_utf8_lossy(&output);
        assert!(
            text.contains("input:hello")
                && text.contains("30 100")
                && text.contains("stderr-marker"),
            "{text}"
        );
    }
}

#[cfg(all(test, unix))]
#[path = "terminal_input_tests.rs"]
mod input_tests;

#[cfg(test)]
mod command_line_tests {
    use super::windows_command_line;

    /// Expected lines follow Microsoft's argument rules ("Parsing C++
    /// command-line arguments"): `2n` backslashes and `"` give `n` and a
    /// delimiter, `2n+1` and `"` give `n` and a literal `"`, other
    /// backslashes are literal.
    #[test]
    fn windows_command_line_quotes_each_argument_back_to_itself() {
        let line = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
            windows_command_line("docker", &args).unwrap()
        };
        assert_eq!(line(&[]), r#""docker""#);
        assert_eq!(line(&["ps", "-a"]), r#""docker" ps -a"#);
        assert_eq!(line(&[""]), r#""docker" """#);
        assert_eq!(line(&["a b", "t\tab"]), "\"docker\" \"a b\" \"t\tab\"");
        assert_eq!(line(&[r#"say "hi""#]), r#""docker" "say \"hi\"""#);
        assert_eq!(line(&[r#"a"b"#]), r#""docker" a\"b"#);
        assert_eq!(line(&[r#"a\"b"#]), r#""docker" a\\\"b"#);
        assert_eq!(line(&[r"C:\dir\"]), r#""docker" C:\dir\"#);
        assert_eq!(line(&[r"C:\A B\"]), r#""docker" "C:\A B\\""#);
        assert_eq!(line(&[r"C:\A B\\"]), r#""docker" "C:\A B\\\\""#);
        assert_eq!(line(&[r"a\\b c"]), r#""docker" "a\\b c""#);
    }

    #[test]
    fn windows_command_line_refuses_a_quote_in_the_program() {
        let error = windows_command_line("do\"cker", &[]).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}

/// Bounded by `DEADLINE`; each waits for an observable event, not a sleep.
/// `terminal_input_tests.rs` is Unix-only (`/bin/cat`, socket shutdown, a C
/// fixture); its queue tests are restated here with the same expectations.
/// Its blocked-input test is not: the console host reads the input pipe
/// whether or not the child reads, so a child cannot hold Hamn's queue back.
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use crate::conpty::windows_tests::{Bounded, DEADLINE, bounded_runtime, reports_columns};
    use std::{
        os::windows::io::{AsRawHandle, FromRawHandle},
        path::PathBuf,
        time::Duration,
    };
    use windows_sys::Win32::{
        Foundation::WAIT_OBJECT_0,
        System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
    };

    /// A session whose drop (job ended, pseudoconsole closed) is bounded by
    /// `DEADLINE`, so no test leaves an unbounded `Drop` when it returns or
    /// unwinds.
    type Live = Bounded<Session>;

    fn bounded(session: Session) -> Live {
        Bounded::new(session, DEADLINE, drop)
    }

    fn system(program: &str) -> PathBuf {
        let root = std::env::var_os("SystemRoot").expect("SystemRoot is set on Windows");
        std::path::Path::new(&root).join("System32").join(program)
    }

    fn session(program: &str, line: &str) -> Live {
        // Built directly: parsing reads the environment (HOME), which a
        // Windows test need not have.
        let invocation = Invocation {
            workspace: crate::preferences::Workspace::Containers,
            args: vec!["version".into()],
            target: String::new(),
            resource: None,
            hamn_profile: None,
            reset_selection: false,
            body: None,
        };
        bounded(Session::spawn_console(&system(program), line, None, invocation, 80, 24).unwrap())
    }

    /// Feeds output to the screen until `done` holds; panics at the deadline.
    async fn run_until(session: &mut Session, what: &str, done: impl Fn(&Session) -> bool) {
        let reached = tokio::time::timeout(DEADLINE, async {
            while !done(session) {
                if let Event::Output(bytes) = session.next().await.unwrap() {
                    session.parser.process(&bytes);
                }
            }
        })
        .await;
        assert!(
            reached.is_ok(),
            "no {what}: exit={:?} ended={} screen={:?}",
            session.exit,
            session.ended,
            session.parser.screen().contents()
        );
    }

    fn finished(session: &Session) -> bool {
        session.exit.is_some() && session.ended
    }

    /// A Kubernetes invocation; its program is `kubectl`.
    fn kubectl(args: &[&str]) -> Invocation {
        Invocation {
            workspace: crate::preferences::Workspace::Kubernetes,
            args: args.iter().map(|arg| arg.to_string()).collect(),
            target: String::new(),
            resource: None,
            hamn_profile: None,
            reset_selection: false,
            body: None,
        }
    }

    /// A fresh directory under the temporary directory, removed on drop.
    struct Scratch(PathBuf);
    impl Scratch {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir()
                .join(format!("hamn-session-{name}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Through `Session::start`'s own path: `cmd.exe` copied as `kubectl.exe`
    /// and found by the given search; no kubectl is installed.
    #[test]
    fn windows_session_runs_an_invocation_and_reports_exit() {
        bounded_runtime(async {
            let scratch = Scratch::new("kubectl");
            let kubectl_exe = scratch.0.join("kubectl.exe");
            std::fs::copy(system("cmd.exe"), &kubectl_exe).unwrap();
            let asked = std::sync::Mutex::new(Vec::new());
            let mut session = bounded(
                Session::start_with(kubectl(&["/c", "echo hi& exit 7"]), 80, 24, |name| {
                    asked.lock().unwrap().push(name.to_string());
                    Some(kubectl_exe.clone())
                })
                .unwrap(),
            );
            assert_eq!(*asked.lock().unwrap(), ["kubectl"]);
            run_until(&mut session, "exit and end", finished).await;
            assert_eq!(session.exit, Some(7));
            assert!(session.parser.screen().contents().contains("hi"), "{:?}", session.parser.screen().contents());
        });
    }

    #[test]
    fn windows_session_eof_cannot_hide_a_late_close_failure() {
        bounded_runtime(async {
            let mut session = session("cmd.exe", "cmd /d /c exit 0");
            run_until(&mut session, "exit", |s| s.exit.is_some()).await;
            let close = session.windows.closing.take().unwrap();
            let (release, wait) = tokio::sync::oneshot::channel();
            session.windows.closing = Some(tokio::spawn(async move {
                close.await.unwrap()?;
                wait.await.unwrap();
                Err(io::Error::other("close failed"))
            }));
            run_until(&mut session, "EOF", |s| s.windows.output.is_none() || s.ended).await;
            assert!(!session.ended);
            release.send(()).unwrap();
            let result = tokio::time::timeout(DEADLINE, session.next()).await.unwrap();
            assert_eq!(result.err().unwrap().to_string(), "close failed");
        });
    }

    #[test]
    fn windows_session_late_success_preserves_the_latest_input_error() {
        bounded_runtime(async {
            let mut session = session("cmd.exe", "cmd /d /c exit 0");
            run_until(&mut session, "exit", |s| s.exit.is_some()).await;
            let writer = session.windows.writer.take().unwrap();
            session.windows.in_flight = 1;
            session.windows.dropped_at_exit = 3;
            assert!(session.write(b"x").is_err());
            let latest = session.input_error.clone();
            session.finish_write(writer, Ok(()));
            assert_eq!(session.input_error, latest);
            assert_eq!(session.queued(), 0);
        });
    }

    /// A program the search does not find is `NotFound`, and no session (the
    /// only owner of a pseudoconsole and its job) exists.
    #[tokio::test]
    async fn windows_session_start_reports_a_missing_program() {
        let asked = std::sync::Mutex::new(Vec::new());
        let result = Session::start_with(kubectl(&["/c", "exit 0"]), 80, 24, |name| {
            asked.lock().unwrap().push(name.to_string());
            None
        });
        let error = match result {
            Ok(session) => {
                drop(bounded(session));
                panic!("a missing program started");
            }
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert_eq!(error.raw_os_error(), Some(2));
        assert_eq!(*asked.lock().unwrap(), ["kubectl"]);
    }

    /// The child exits while a write is blocked (a reader that never reads
    /// stands in for the console input): the queue behind that write is
    /// reported at the exit, before the write returns; when that write fails,
    /// its report counts its own chunk and that queue together.
    #[test]
    fn windows_session_exit_reports_queued_input_at_once() {
        bounded_runtime(async {
            let mut session = session("PING.EXE", "ping -n 30 127.0.0.1");
            let (reader, writer) = std::io::pipe().unwrap();
            let console_input = session
                .windows
                .writer
                .replace(std::fs::File::from(std::os::windows::io::OwnedHandle::from(writer)));
            let total = 1024 * 1024;
            session.input(&vec![b'x'; total]).unwrap();
            session.signal(libc::SIGTERM).unwrap();
            run_until(&mut session, "exit", |s| s.exit.is_some()).await;
            assert!(session.windows.writing.is_some(), "the write was not blocked");
            let in_flight = session.windows.in_flight;
            assert_eq!(in_flight, 8192);
            let queued = total - in_flight;
            let error = session.input_error.clone().unwrap_or_default();
            assert!(
                error.contains(&format!("CLI exited: {queued} queued input bytes were not delivered")),
                "{error:?}"
            );
            assert!(session.input.is_empty() && session.input_closed);
            // The reader goes away: the blocked write fails, and its report keeps
            // the queue reported at the exit.
            drop(reader);
            run_until(&mut session, "the write's return", |s| s.windows.writing.is_none()).await;
            let error = session.input_error.clone().unwrap();
            assert!(
                error.contains("PTY write failed")
                    && error.contains(&format!("{total} queued input bytes were not delivered")),
                "{error}"
            );
            assert_eq!((session.windows.in_flight, session.windows.dropped_at_exit), (0, 0));
            drop(console_input);
        });
    }

    /// `ping -n 30` runs about 29 s; only Ctrl-C ends it within the deadline,
    /// and `signal(SIGINT)` never ends the job.
    #[test]
    fn windows_session_interrupt_reaches_the_child() {
        bounded_runtime(async {
            let mut session = session("PING.EXE", "ping -n 30 127.0.0.1");
            run_until(&mut session, "a reply", |s| s.parser.screen().contents().contains("TTL=")).await;
            session.signal(libc::SIGINT).unwrap();
            // Ctrl-C goes through the input; the job is not ended for it.
            assert!(session.windows.conpty.is_some() && session.input.front() == Some(&3));
            run_until(&mut session, "exit after Ctrl-C", finished).await;
        });
    }

    /// The tree of `conpty`'s own test: a member on the pseudoconsole
    /// (`choice.exe`) and one with its own console (`ping.exe`).
    #[test]
    fn windows_session_drop_ends_the_tree() {
        bounded_runtime(async {
            let tree = "cmd /c start \"\" ping -n 60 127.0.0.1 & choice /t 60 /d y";
            let session = session("cmd.exe", tree);
            let conpty = session.windows.conpty.as_ref().unwrap();
            let start = std::time::Instant::now();
            let members = loop {
                let members: Vec<_> = conpty
                    .job_members()
                    .unwrap()
                    .into_iter()
                    .filter_map(|pid| {
                        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
                        (!raw.is_null()).then(|| unsafe {
                            std::os::windows::io::OwnedHandle::from_raw_handle(raw)
                        })
                    })
                    .collect();
                if members.len() >= 3 {
                    break members;
                }
                assert!(start.elapsed() < DEADLINE, "{} members", members.len());
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            drop(session);
            for member in members {
                let ended = unsafe {
                    WaitForSingleObject(member.as_raw_handle(), DEADLINE.as_millis() as u32)
                };
                assert_eq!(ended, WAIT_OBJECT_0, "a member outlived the session");
            }
        });
    }

    #[test]
    fn windows_session_input_queue_rejects_whole_overflow_and_preserves_accepted_order() {
        bounded_runtime(async {
            let mut session = session("PING.EXE", "ping -n 30 127.0.0.1");
            session.input(b"first").unwrap();
            let rest = vec![b'x'; INPUT_LIMIT - 5];
            session.input(&rest).unwrap();
            assert!(session.input(b"rejected").is_err());
            assert_eq!(session.input.len(), INPUT_LIMIT);
            assert_eq!(session.input.iter().take(5).copied().collect::<Vec<_>>(), b"first");
            assert!(session.input_error.as_ref().unwrap().contains("8 new bytes were not sent"));
            session.close_input("test closure");
            assert!(session.input(b"after close").is_err());
            assert!(session.input_error.as_ref().unwrap().contains("PTY input is closed"));
            session.signal(libc::SIGTERM).unwrap();
            run_until(&mut session, "exit after SIGTERM", finished).await;
        });
    }

    /// A write into a pipe whose reader is gone fails; every queued byte is
    /// reported, and none is written again.
    #[test]
    fn windows_session_failed_write_reports_all_pending_bytes_without_replaying_input() {
        bounded_runtime(async {
            let mut session = session("PING.EXE", "ping -n 30 127.0.0.1");
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            let console_input = session
                .windows
                .writer
                .replace(std::fs::File::from(std::os::windows::io::OwnedHandle::from(writer)));
            session.input(b"not-delivered").unwrap();
            run_until(&mut session, "closed input", |s| s.input_closed).await;
            let error = session.input_error.clone().unwrap();
            assert!(
                error.contains("PTY write failed") && error.contains("13 queued input bytes were not delivered"),
                "{error}"
            );
            assert!(session.input.is_empty() && session.windows.in_flight == 0);
            assert!(session.input(b"again").is_err());
            assert_eq!(session.signal(libc::SIGINT).unwrap_err().kind(), io::ErrorKind::BrokenPipe);
            assert!(session.interrupt_input().is_err());
            assert!(session.input_error.as_ref().unwrap().starts_with("Interrupt failed"));
            drop(console_input);
        });
    }

    /// `interrupt_input` discards the queue, and its `0x03` still ends the child.
    #[test]
    fn windows_session_interrupt_input_discards_the_queue() {
        bounded_runtime(async {
            let mut session = session("PING.EXE", "ping -n 30 127.0.0.1");
            run_until(&mut session, "a reply", |s| s.parser.screen().contents().contains("TTL=")).await;
            session.input(&vec![b'x'; 512 * 1024]).unwrap();
            let pending = session.input.len();
            session.interrupt_input().unwrap();
            assert_eq!(session.input.iter().copied().collect::<Vec<_>>(), [3]);
            assert!(
                session.input_error.as_ref().unwrap().contains(&format!("discarded {pending} queued bytes"))
            );
            run_until(&mut session, "exit after interrupt", finished).await;
        });
    }

    /// A resize reaches the console: `mode con` reports the new width, as its
    /// `Columns:` value (a bare "100" also matches the rows, a path or the
    /// echoed input), after it reported the old one.
    #[test]
    fn windows_session_resize_reaches_the_console() {
        bounded_runtime(async {
            let mut session = session("cmd.exe", "cmd /k");
            run_until(&mut session, "a prompt", |s| s.parser.screen().contents().contains('>')).await;
            session.input(b"mode con\r").unwrap();
            run_until(&mut session, "Columns: 80", |s| {
                reports_columns(&s.parser.screen().contents(), 80)
            })
            .await;
            let before = session.parser.screen().contents();
            assert!(!reports_columns(&before, 100), "{before:?}");
            session.resize(100, 33).unwrap();
            session.input(b"mode con\r").unwrap();
            run_until(&mut session, "Columns: 100", |s| {
                reports_columns(&s.parser.screen().contents(), 100)
            })
            .await;
            session.signal(libc::SIGTERM).unwrap();
            run_until(&mut session, "exit after SIGTERM", finished).await;
        });
    }
}
