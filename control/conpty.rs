//! A child process on a Windows pseudoconsole (ConPTY), owned by a job.
//!
//! Contract:
//! - [`Conpty::spawn`] runs the program at `application`, which must be an
//!   absolute path (`InvalidInput` otherwise, before anything is created), as
//!   `lpApplicationName`, so no current-directory or PATH search picks it;
//!   `command_line` (passed verbatim as
//!   `lpCommandLine`, no interior NUL) on a new pseudoconsole of
//!   `columns` x `rows`, suspended; adds it to a [`Job`]; then resumes it, so
//!   the child runs no code outside the job. A failure at any step ends the
//!   child, closes everything created so far, and returns the error.
//! - Output: [`Conpty::next_output`], or the receiver [`Conpty::take_output`]
//!   hands out once (after which `next_output` is `None`), yields the terminal byte stream in
//!   order; `None` is the end (the pseudoconsole closed its output). A reader
//!   thread owns the blocking read; it never stops draining, so closing
//!   cannot deadlock on an unread pipe.
//! - [`Conpty::write`] sends input bytes. It is a blocking pipe write and
//!   returns when the bytes are accepted, which a child that never reads can
//!   delay; call it off the async executor.
//! - [`Conpty::wait`] blocks until the leader exits and returns its exit
//!   code; call it from a blocking context. [`Conpty::exit_handle`] returns an
//!   [`ExitHandle`] on a duplicate of the leader handle that waits the same
//!   way without borrowing the `Conpty`. [`Conpty::resize`] sets the size.
//!   [`Conpty::take_input`] hands out the input pipe once, so a blocking task
//!   can own the writes; `write` then fails with `BrokenPipe`. A write in
//!   progress fails once the pseudoconsole is closed.
//! - [`Conpty::close`] (also on drop) ends the whole job, drops the input,
//!   closes the pseudoconsole, and joins the reader. Idempotent. The reader
//!   waits while a taken output receiver is full, so its holder drops the
//!   receiver or keeps reading until `close` returns.
//!
//! Why `ClosePseudoConsole` is not called from the reader: before Windows 11
//! 24H2 it waits for the console to exit, which needs the output pipe
//! drained; from 24H2 it returns at once. "Don't call `ClosePseudoConsole` on
//! the same thread that you're reading the output pipe from"
//! (<https://learn.microsoft.com/en-us/windows/console/closepseudoconsole>).
//!
//! Why not std `Command`: the attribute-list API it would need is unstable,
//! the same reason as `process_job`'s rejected design B.
#![allow(dead_code, reason = "the Windows terminal session (T3c-6b) uses it")]
use crate::process_job::Job;
use std::{
    ffi::c_void,
    fs::File,
    io::{self, Read, Write},
    mem,
    os::windows::io::{AsHandle, AsRawHandle, FromRawHandle, OwnedHandle},
    path::Path,
    ptr,
    thread::JoinHandle,
};
use tokio::sync::mpsc;
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE, S_OK, WAIT_OBJECT_0},
    System::{
        Console::{COORD, ClosePseudoConsole, CreatePseudoConsole, HPCON, ResizePseudoConsole},
        Pipes::CreatePipe,
        Threading::{
            CREATE_SUSPENDED, CreateProcessW, DeleteProcThreadAttributeList,
            EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
            InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW,
            UpdateProcThreadAttribute, WaitForSingleObject,
        },
    },
};

/// Bytes the reader may read at once; also the largest output event.
const READ_SIZE: usize = 8192;
/// Output events buffered before the reader waits for the consumer.
const OUTPUT_QUEUE: usize = 64;

pub struct Conpty {
    pseudoconsole: Option<HPCON>,
    input: Option<File>,
    output: Option<mpsc::Receiver<io::Result<Vec<u8>>>>,
    reader: Option<JoinHandle<()>>,
    leader: OwnedHandle,
    job: Job,
}

fn owned(raw: HANDLE) -> OwnedHandle {
    // SAFETY: only called on a handle a successful Win32 call just returned.
    unsafe { OwnedHandle::from_raw_handle(raw) }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn hresult(result: i32) -> io::Result<()> {
    if result == S_OK {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(result))
    }
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    let (mut read, mut write) = (ptr::null_mut(), ptr::null_mut());
    check(unsafe { CreatePipe(&mut read, &mut write, ptr::null(), 0) })?;
    Ok((owned(read), owned(write)))
}

/// UTF-16 with a terminating NUL; `InvalidInput` for an interior NUL.
fn wide(text: &std::ffi::OsStr, what: &str) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    let mut units: Vec<u16> = text.encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the {what} contains a NUL"),
        ));
    }
    units.push(0);
    Ok(units)
}

/// Waits for `process` to exit; its exit code.
fn wait_exit(process: &OwnedHandle) -> io::Result<u32> {
    let handle = process.as_raw_handle();
    if unsafe { WaitForSingleObject(handle, INFINITE) } != WAIT_OBJECT_0 {
        return Err(io::Error::last_os_error());
    }
    let mut code = 0;
    check(unsafe { GetExitCodeProcess(handle, &mut code) })?;
    Ok(code)
}

/// A duplicate of the leader handle: waiting on it needs no `Conpty` borrow,
/// and it keeps the exit code readable after the `Conpty` is closed.
pub struct ExitHandle(OwnedHandle);

impl ExitHandle {
    /// Blocks until the leader exits; its exit code.
    pub fn wait(&self) -> io::Result<u32> {
        wait_exit(&self.0)
    }
}

fn coord(columns: u16, rows: u16) -> COORD {
    COORD {
        X: columns as i16,
        Y: rows as i16,
    }
}

/// The attribute list that hands `pseudoconsole` to `CreateProcessW`.
struct AttributeList(Vec<usize>);

impl AttributeList {
    fn new(pseudoconsole: HPCON) -> io::Result<Self> {
        let mut bytes = 0;
        // The first call only reports the size and "fails" with
        // ERROR_INSUFFICIENT_BUFFER.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), 1, 0, &mut bytes) };
        // `usize` storage keeps the list aligned.
        let mut storage = vec![0usize; bytes.div_ceil(mem::size_of::<usize>())];
        check(unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 1, 0, &mut bytes)
        })?;
        // Only an initialized list may be deleted, so the guard starts here.
        let mut list = Self(storage);
        let set = unsafe {
            UpdateProcThreadAttribute(
                list.raw(),
                0,
                PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                // The attribute's value is the HPCON itself, not its address.
                pseudoconsole as *const c_void,
                mem::size_of::<HPCON>(),
                ptr::null_mut(),
                ptr::null(),
            )
        };
        check(set)?;
        Ok(list)
    }

    fn raw(&mut self) -> *mut c_void {
        self.0.as_mut_ptr().cast()
    }
}

impl Drop for AttributeList {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.raw()) };
    }
}

/// Owns a pseudoconsole and the read end of its output until `Conpty` takes
/// them, so a failed `spawn` closes both, the pipe first: `ClosePseudoConsole`
/// must not run while an open output pipe is unread.
struct Pseudoconsole {
    console: Option<HPCON>,
    output: Option<OwnedHandle>,
}

impl Pseudoconsole {
    /// The output pipe moves out first so the console stays guarded while
    /// the reader thread (which can fail to start) is created.
    fn take_output(&mut self) -> OwnedHandle {
        self.output.take().expect("the output pipe is taken once")
    }

    /// Hands the console to its owner; nothing fails after this.
    fn release(&mut self) -> HPCON {
        self.console
            .take()
            .expect("the pseudoconsole is released once")
    }
}

impl Drop for Pseudoconsole {
    fn drop(&mut self) {
        drop(self.output.take());
        if let Some(console) = self.console.take() {
            unsafe { ClosePseudoConsole(console) };
        }
    }
}

/// Reads until the pseudoconsole closes its output. After the consumer is
/// gone it keeps reading and discards, which is what lets `close` finish.
fn read_output(mut pipe: File, queue: mpsc::Sender<io::Result<Vec<u8>>>) {
    let mut buffer = [0u8; READ_SIZE];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) => return,
            Ok(count) => {
                let _ = queue.blocking_send(Ok(buffer[..count].to_vec()));
            }
            Err(error) => {
                let _ = queue.blocking_send(Err(error));
                return;
            }
        }
    }
}

impl Conpty {
    pub fn spawn(
        application: &Path,
        command_line: &str,
        columns: u16,
        rows: u16,
    ) -> io::Result<Self> {
        if !application.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "the application path is not absolute: {}",
                    application.display()
                ),
            ));
        }
        let application = wide(application.as_os_str(), "application path")?;
        let mut command = wide(command_line.as_ref(), "command line")?;

        let (input_read, input_write) = pipe()?;
        let (output_read, output_write) = pipe()?;
        let mut raw = 0;
        hresult(unsafe {
            CreatePseudoConsole(
                coord(columns, rows),
                input_read.as_raw_handle(),
                output_write.as_raw_handle(),
                0,
                &mut raw,
            )
        })?;
        let mut pseudoconsole = Pseudoconsole {
            console: Some(raw),
            output: Some(output_read),
        };
        // The pseudoconsole holds its own copies of its two ends.
        drop((input_read, output_write));

        let mut attributes = AttributeList::new(raw)?;
        let mut startup: STARTUPINFOEXW = unsafe { mem::zeroed() };
        startup.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
        // A parent whose own stdio is redirected (a service, a test runner)
        // would otherwise hand those handles to the child, which then writes
        // past the pseudoconsole. Invalid handles make it use the console.
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        startup.StartupInfo.hStdError = INVALID_HANDLE_VALUE;
        startup.lpAttributeList = attributes.raw();
        let mut created: PROCESS_INFORMATION = unsafe { mem::zeroed() };
        check(unsafe {
            CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                ptr::null(),
                ptr::null(),
                0,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED,
                ptr::null(),
                ptr::null(),
                &startup.StartupInfo,
                &mut created,
            )
        })?;
        let (leader, thread) = (owned(created.hProcess), owned(created.hThread));
        drop(attributes);

        let job = Job::adopt(leader.as_handle())
            .map_err(|error| spawn_error(error, end_suspended(&leader)))?;
        if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
            let error = io::Error::last_os_error();
            return Err(spawn_error(error, job.terminate()));
        }

        let (queue, output) = mpsc::channel(OUTPUT_QUEUE);
        let pipe = File::from(pseudoconsole.take_output());
        let reader = std::thread::Builder::new()
            .name("conpty-output".into())
            .spawn(move || read_output(pipe, queue))?;
        Ok(Self {
            pseudoconsole: Some(pseudoconsole.release()),
            input: Some(File::from(input_write)),
            output: Some(output),
            reader: Some(reader),
            leader,
            job,
        })
    }

    /// The output receiver, once; the caller then owns the stream.
    pub fn take_output(&mut self) -> Option<mpsc::Receiver<io::Result<Vec<u8>>>> {
        self.output.take()
    }

    /// The input pipe, once; the caller then owns the writes.
    pub fn take_input(&mut self) -> Option<File> {
        self.input.take()
    }

    /// Process IDs in the job, for tests that watch the whole tree.
    #[cfg(test)]
    pub(crate) fn job_members(&self) -> io::Result<Vec<u32>> {
        self.job.members()
    }

    /// The next chunk of terminal output; `None` once the console is closed.
    pub async fn next_output(&mut self) -> Option<io::Result<Vec<u8>>> {
        self.output.as_mut()?.recv().await
    }

    pub fn write(&self, bytes: &[u8]) -> io::Result<()> {
        match &self.input {
            Some(input) => (&*input).write_all(bytes),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    pub fn resize(&self, columns: u16, rows: u16) -> io::Result<()> {
        match self.pseudoconsole {
            Some(console) => hresult(unsafe { ResizePseudoConsole(console, coord(columns, rows)) }),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    /// Blocks until the leader exits; its exit code.
    pub fn wait(&self) -> io::Result<u32> {
        wait_exit(&self.leader)
    }

    /// A waiter on a duplicate of the leader handle.
    pub fn exit_handle(&self) -> io::Result<ExitHandle> {
        Ok(ExitHandle(self.leader.try_clone()?))
    }

    pub fn close(&mut self) -> io::Result<()> {
        // An explicit close already returned any error to its caller. Drop
        // must not terminate again or print that error over the TUI.
        if self.reader.is_none() {
            return Ok(());
        }
        // Ends every member first, so the console has no client left to wait
        // for; dropping the receiver makes the reader discard from here on.
        let ended = self.job.terminate();
        self.output = None;
        self.input = None;
        if let Some(console) = self.pseudoconsole.take() {
            unsafe { ClosePseudoConsole(console) };
        }
        if let Some(reader) = self.reader.take()
            && reader.join().is_err()
        {
            return Err(io::Error::other("the output reader panicked"));
        }
        ended
    }
}

impl Drop for Conpty {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            crate::query_process::report(format!("cannot close pseudoconsole: {error}"));
        }
    }
}

/// Before adoption there may be no job. Use the same bounded process
/// termination as the job's fallback, including when termination fails.
fn end_suspended(process: &OwnedHandle) -> io::Result<()> {
    crate::process_job::end_process(process.as_handle())
}

fn spawn_error(error: io::Error, cleanup: io::Result<()>) -> io::Error {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => io::Error::other(format!(
            "{error}; could not end the suspended console child: {cleanup}"
        )),
    }
}

#[cfg(test)]
pub(crate) mod windows_tests {
    use super::*;
    use std::time::Duration;
    use tokio::time::timeout;

    pub(crate) const DEADLINE: Duration = Duration::from_secs(10);

    /// Output until it contains `needle`, within the deadline.
    async fn output_until(console: &mut Conpty, needle: &str) -> String {
        output_matching(console, needle, |seen| seen.contains(needle)).await
    }

    /// Output until `done` accepts it, within the deadline; `what` names it.
    async fn output_matching(
        console: &mut Conpty,
        what: &str,
        done: impl Fn(&str) -> bool,
    ) -> String {
        let mut seen = String::new();
        let found = timeout(DEADLINE, async {
            while !done(&seen) {
                match console.next_output().await {
                    Some(Ok(chunk)) => seen.push_str(&String::from_utf8_lossy(&chunk)),
                    Some(Err(error)) => return format!("read error: {error}"),
                    None => return "output ended".into(),
                }
            }
            String::new()
        })
        .await;
        let why = found.unwrap_or_else(|_| "deadline".into());
        assert!(why.is_empty(), "no {what:?} in {seen:?}: {why}");
        seen
    }

    /// A synchronize-only handle cannot kill the suspended child. Keep the
    /// real handle for cleanup even if the production wait never returns.
    #[test]
    fn windows_conpty_failed_termination_does_not_wait_forever() {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        let child = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "exit 0"])
            .creation_flags(CREATE_SUSPENDED)
            .spawn()
            .unwrap();
        let mut child = Bounded::new(child, DEADLINE, |mut child| {
            let _ = child.kill();
            let _ = child.wait();
        });
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, child.id()) };
        assert!(!handle.is_null());
        let result = run_bounded(owned(handle), 2 * DEADLINE, |handle| end_suspended(&handle));
        assert!(child.try_wait().unwrap().is_none());
        let error = result.expect("suspended process cleanup hung").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    /// `%SystemRoot%\System32\cmd.exe`.
    fn cmd() -> std::path::PathBuf {
        let root = std::env::var_os("SystemRoot").expect("SystemRoot is set on Windows");
        std::path::Path::new(&root).join(r"System32\cmd.exe")
    }

    /// The leader's exit code, waited on through a separate waiter (a
    /// duplicate handle). The wait has the deadline first, so `wait` returns
    /// at once instead of blocking the test forever.
    fn exit_code(console: &Conpty) -> u32 {
        let waiter = console.exit_handle().unwrap();
        let wait = DEADLINE.as_millis() as u32;
        let exited = unsafe { WaitForSingleObject(waiter.0.as_raw_handle(), wait) };
        assert_eq!(exited, WAIT_OBJECT_0, "the leader did not exit");
        waiter.wait().unwrap()
    }

    /// Runs `close(value)` on its own thread and waits at most `deadline`.
    /// `None` when it did not finish. A plain thread: a stuck one does not
    /// hold the test runtime (it is leaked, which ends with the process).
    pub(crate) fn run_bounded<T: Send + 'static, R: Send + 'static>(
        value: T,
        deadline: Duration,
        close: fn(T) -> R,
    ) -> Option<R> {
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(close(value));
        });
        finished.recv_timeout(deadline).ok()
    }

    /// Owns a value whose teardown may hang, so a test never leaves that
    /// teardown to an unbounded `Drop`. Dropping runs `close` on its own
    /// thread; if it misses the deadline the drop panics, except while the
    /// test is already panicking (a second panic would abort the run), when
    /// it is reported on stderr instead.
    pub(crate) struct Bounded<T: Send + 'static> {
        value: Option<T>,
        deadline: Duration,
        close: fn(T),
    }

    impl<T: Send + 'static> Bounded<T> {
        pub(crate) fn new(value: T, deadline: Duration, close: fn(T)) -> Self {
            Self { value: Some(value), deadline, close }
        }
    }

    impl<T: Send + 'static> std::ops::Deref for Bounded<T> {
        type Target = T;
        fn deref(&self) -> &T {
            self.value.as_ref().expect("closed")
        }
    }

    impl<T: Send + 'static> std::ops::DerefMut for Bounded<T> {
        fn deref_mut(&mut self) -> &mut T {
            self.value.as_mut().expect("closed")
        }
    }

    impl<T: Send + 'static> Drop for Bounded<T> {
        fn drop(&mut self) {
            let Some(value) = self.value.take() else { return };
            if run_bounded(value, self.deadline, self.close).is_some() {
                return;
            }
            if std::thread::panicking() {
                eprintln!("hamn test: close missed its {:?} deadline", self.deadline);
            } else {
                panic!("close missed its {:?} deadline", self.deadline);
            }
        }
    }

    /// Ends `runtime` with `shutdown_timeout(deadline)`; `false` when blocking
    /// work (a hung `ClosePseudoConsole` or exit wait) was still running at
    /// the deadline. A runtime's own drop waits for that work with no
    /// deadline, so a test must not leave the runtime to drop.
    pub(crate) fn shutdown_within(runtime: tokio::runtime::Runtime, deadline: Duration) -> bool {
        let start = std::time::Instant::now();
        runtime.shutdown_timeout(deadline);
        start.elapsed() < deadline
    }

    /// Runs a test body on a runtime of its own and ends that runtime within
    /// `deadline`, on return and on unwind. Blocking work still running then
    /// fails the test, except while the body is already panicking (its panic
    /// is kept and the miss is reported on stderr).
    pub(crate) fn bounded_runtime_within<F: std::future::Future>(
        deadline: Duration,
        body: F,
    ) -> F::Output {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let outcome =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| runtime.block_on(body)));
        let ended = shutdown_within(runtime, deadline);
        match outcome {
            Ok(output) => {
                assert!(ended, "blocking work still ran {deadline:?} after the test ended");
                output
            }
            Err(panic) => {
                if !ended {
                    eprintln!("hamn test: blocking work still ran {deadline:?} after the test failed");
                }
                std::panic::resume_unwind(panic)
            }
        }
    }

    /// `bounded_runtime_within(DEADLINE, body)`: what a `#[tokio::test]` body
    /// becomes, so no test hangs in the runtime's drop.
    pub(crate) fn bounded_runtime<F: std::future::Future>(body: F) -> F::Output {
        bounded_runtime_within(DEADLINE, body)
    }

    /// `Conpty::spawn` that must fail; an unexpected success is closed through
    /// the bounded guard before the test panics.
    pub(crate) fn spawn_fails(application: &std::path::Path, line: &str) -> io::Error {
        match Conpty::spawn(application, line, 80, 24) {
            Ok(console) => {
                drop(Bounded::new(console, DEADLINE, drop));
                panic!("{line:?} was spawned");
            }
            Err(error) => error,
        }
    }

    /// A console whose drop is bounded by `DEADLINE`.
    type Console = Bounded<Conpty>;

    fn spawn(command_line: &str, columns: u16, rows: u16) -> Console {
        let console = Conpty::spawn(&cmd(), command_line, columns, rows).unwrap();
        Bounded::new(console, DEADLINE, drop)
    }

    /// `close` and its result, failing at the deadline if it never returns.
    fn close_within_deadline(mut console: Console) -> io::Result<()> {
        let value = console.value.take().expect("closed");
        run_bounded(value, DEADLINE, |mut console| console.close())
            .expect("close did not return")
    }

    #[test]
    fn windows_bounded_drop_panics_when_close_misses_the_deadline() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let guard = Bounded::new(blocked, Duration::from_millis(50), |blocked| {
            let _ = blocked.recv();
        });
        let panic = std::panic::catch_unwind(move || drop(guard)).unwrap_err();
        let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(message.contains("deadline"), "{message:?}");
        drop(release); // lets the leaked close thread end
    }

    #[test]
    fn windows_bounded_drop_does_not_double_panic_while_panicking() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let panic = std::panic::catch_unwind(move || {
            let _guard = Bounded::new(blocked, Duration::from_millis(50), |blocked| {
                let _ = blocked.recv();
            });
            panic!("test body failed");
        })
        .unwrap_err();
        // The body's own panic survives; a guard panic would have aborted.
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"test body failed"));
        drop(release);
    }

    /// A blocking task that never ends must be reported at the deadline, not
    /// waited for by the runtime's drop.
    #[test]
    fn windows_bounded_runtime_fails_when_blocking_work_misses_the_deadline() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let start = std::time::Instant::now();
        let panic = std::panic::catch_unwind(move || {
            bounded_runtime_within(Duration::from_millis(50), async move {
                tokio::task::spawn_blocking(move || {
                    let _ = blocked.recv();
                });
            })
        })
        .unwrap_err();
        let message = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(message.contains("blocking work still ran"), "{message:?}");
        assert!(start.elapsed() < DEADLINE, "the bound did not fire");
        drop(release); // lets the leaked blocking thread end
    }

    #[test]
    fn windows_bounded_runtime_keeps_the_body_panic_and_returns_finished_work() {
        let (release, blocked) = std::sync::mpsc::channel::<()>();
        let panic = std::panic::catch_unwind(move || {
            bounded_runtime_within(Duration::from_millis(50), async move {
                tokio::task::spawn_blocking(move || {
                    let _ = blocked.recv();
                });
                panic!("test body failed");
            })
        })
        .unwrap_err();
        assert_eq!(panic.downcast_ref::<&str>(), Some(&"test body failed"));
        drop(release);
        let value = bounded_runtime(async { tokio::task::spawn_blocking(|| 7).await.unwrap() });
        assert_eq!(value, 7);
    }

    #[test]
    fn windows_bounded_drop_runs_close_once_within_the_deadline() {
        let closed = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let guard = Bounded::new(closed.clone(), DEADLINE, |closed| {
            closed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        });
        drop(guard);
        assert_eq!(closed.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// Whether `text` has `mode con`'s `Columns:` reporting exactly
    /// `columns`. ConPTY may render the padding as cursor moves, so
    /// whitespace and CSI sequences after the label are skipped.
    pub(crate) fn reports_columns(text: &str, columns: u16) -> bool {
        let want = columns.to_string();
        text.match_indices("Columns:").any(|(at, label)| {
            let mut rest = text[at + label.len()..].trim_start();
            while let Some(csi) = rest.strip_prefix("\x1b[") {
                // Parameters and intermediates, then one final byte 0x40-0x7E.
                match csi.find(|c: char| ('\x40'..='\x7e').contains(&c)) {
                    Some(end) => rest = csi[end + 1..].trim_start(),
                    None => return false,
                }
            }
            rest.strip_prefix(want.as_str())
                .and_then(|after| after.chars().next())
                .is_some_and(|next| !next.is_ascii_digit())
        })
    }

    #[test]
    fn windows_conpty_columns_match_only_the_columns_value() {
        assert!(reports_columns("    Columns:        100\r\n", 100));
        assert!(reports_columns("Columns:\x1b[8C100\r", 100));
        assert!(!reports_columns("    Columns:        80\r\n", 100));
        // Rows and columns swapped: a bare "100" match passed this.
        assert!(!reports_columns("    Lines:          100\r\n    Columns:        30\r\n", 100));
        assert!(!reports_columns("C:\\100>    Columns:        80\r\n", 100));
        assert!(!reports_columns("Columns: 1000\r\n", 100));
        // The value may still be arriving.
        assert!(!reports_columns("Columns: 100", 100));
    }

    #[test]
    fn windows_conpty_spawn_failures_return_errors_and_leave_nothing_behind() {
        spawn_fails(&cmd(), "cmd /c echo \0");
        // CreateProcessW fails after the pseudoconsole exists.
        let missing = std::env::temp_dir().join("hamn-no-such-program-t3c6a.exe");
        for _ in 0..3 {
            spawn_fails(&missing, "hamn-no-such-program-t3c6a");
        }
    }

    /// A relative name is refused before anything is created, so a
    /// same-named program in the current directory is never chosen.
    #[test]
    fn windows_conpty_rejects_relative_application() {
        let error = spawn_fails(std::path::Path::new("cmd.exe"), "cmd /c exit 0");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
    }

    #[tokio::test]
    async fn windows_conpty_relays_child_output() {
        let mut console = spawn("cmd /c echo hi", 80, 24);
        output_until(&mut console, "hi").await;
    }

    #[tokio::test]
    async fn windows_conpty_relays_input() {
        let mut console =
            spawn("cmd /v:on /c \"set /p X=& echo got !X!\"", 80, 24);
        console.write(b"abc\r").unwrap();
        output_until(&mut console, "got abc").await;
    }

    #[tokio::test]
    async fn windows_conpty_reports_exit_code() {
        let console = spawn("cmd /c exit 5", 80, 24);
        assert_eq!(exit_code(&console), 5);
    }

    #[tokio::test]
    async fn windows_conpty_resize_reaches_child() {
        let mut console = spawn("cmd /k mode con", 80, 24);
        let before =
            output_matching(&mut console, "Columns: 80", |seen| reports_columns(seen, 80)).await;
        assert!(!reports_columns(&before, 100), "{before:?}");
        console.resize(100, 30).unwrap();
        console.write(b"mode con\r").unwrap();
        output_matching(&mut console, "Columns: 100", |seen| reports_columns(seen, 100)).await;
    }

    /// A leader, a member on the pseudoconsole (`choice.exe`), and a member
    /// with its own console and console host (`ping.exe`: `start ""` without
    /// `/b` is CREATE_NEW_CONSOLE), so closing the pseudoconsole does not
    /// reach the second and only the job can end it.
    const TREE: &str = "cmd /c start \"\" ping -n 60 127.0.0.1 & choice /t 60 /d y";

    struct Member {
        pid: u32,
        image: String,
        handle: OwnedHandle,
    }

    impl Member {
        /// `None` when the process is already gone.
        fn open(pid: u32) -> Option<Self> {
            use windows_sys::Win32::System::Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                QueryFullProcessImageNameW,
            };
            let access = PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION;
            let raw = unsafe { OpenProcess(access, 0, pid) };
            if raw.is_null() {
                return None;
            }
            let handle = owned(raw);
            let mut name = [0u16; 512];
            let mut len = name.len() as u32;
            let image = match unsafe {
                QueryFullProcessImageNameW(handle.as_raw_handle(), 0, name.as_mut_ptr(), &mut len)
            } {
                0 => "?".to_string(),
                _ => String::from_utf16_lossy(&name[..len as usize])
                    .rsplit('\\')
                    .next()
                    .unwrap_or("?")
                    .to_ascii_lowercase(),
            };
            Some(Self { pid, image, handle })
        }

        fn has_exited(&self, wait_ms: u32) -> bool {
            unsafe { WaitForSingleObject(self.handle.as_raw_handle(), wait_ms) == WAIT_OBJECT_0 }
        }

        fn describe(&self) -> String {
            format!("{}:{}", self.image, self.pid)
        }
    }

    /// Waits until the job holds the whole tree and opens each member.
    async fn tree_members(console: &Conpty) -> Vec<Member> {
        let start = std::time::Instant::now();
        loop {
            let members: Vec<_> = console
                .job
                .members()
                .unwrap()
                .into_iter()
                .filter_map(Member::open)
                .collect();
            let has = |image: &str| members.iter().any(|m| m.image == image);
            if has("cmd.exe") && has("choice.exe") && has("ping.exe") {
                return members;
            }
            let seen: Vec<_> = members.iter().map(Member::describe).collect();
            assert!(start.elapsed() < DEADLINE, "members: {seen:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn member<'a>(members: &'a [Member], image: &str) -> &'a Member {
        members.iter().find(|m| m.image == image).unwrap()
    }

    #[tokio::test]
    async fn windows_conpty_close_ends_process_tree() {
        let console = spawn(TREE, 80, 24);
        let members = tree_members(&console).await;
        close_within_deadline(console).unwrap();
        for member in members {
            assert!(
                member.has_exited(DEADLINE.as_millis() as u32),
                "{} outlived close",
                member.describe()
            );
        }
    }

    /// Sensitivity of the test above, observed without touching product code:
    /// once closing the pseudoconsole has ended the leader, the own-console
    /// member is still running, so only the job ends it. Members on the
    /// pseudoconsole are not asserted: `choice.exe` was still alive 10 s after
    /// the close on hosted Windows ARM64.
    #[tokio::test]
    async fn windows_conpty_pseudoconsole_close_alone_leaves_own_console_member() {
        let mut console = spawn(TREE, 80, 24);
        let members = tree_members(&console).await;
        let pseudoconsole = console.pseudoconsole.take().unwrap();
        // Nothing reads the output here; the queue holds far more than this tree writes.
        unsafe { ClosePseudoConsole(pseudoconsole) };
        let wait = DEADLINE.as_millis() as u32;
        assert!(member(&members, "cmd.exe").has_exited(wait));
        let own = member(&members, "ping.exe");
        assert!(
            !own.has_exited(0),
            "{} ended with the pseudoconsole",
            own.describe()
        );
        close_within_deadline(console).unwrap();
        assert!(own.has_exited(wait), "{} outlived the job", own.describe());
    }
}
