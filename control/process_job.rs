//! A Windows Job Object that owns a child and everything it starts.
//!
//! Contract:
//! - [`spawn`] starts `command` suspended, assigns it to a new job whose
//!   handle closing kills every member (`KILL_ON_JOB_CLOSE`), and only then
//!   resumes it, so the child runs no code outside the job. It returns the
//!   tokio [`Child`] (its pipes and exit status work as usual) and the
//!   [`Job`]. The caller must not set `creation_flags`: `spawn` replaces
//!   them. A failed assignment or resume requests termination and waits up to
//!   `LEADER_EXIT_WAIT` for exit even if termination failed. The original
//!   error is returned with cleanup details if exit could not be confirmed.
//! - Dropping or [`Job::terminate`]ing the [`Job`] ends the whole group, then
//!   waits (at most [`LEADER_EXIT_WAIT`]) until the leader has exited.
//!   Descendants end shortly after; they are not waited for.
//! - If ending the group failed or timed out (in `terminate` or in `Drop`),
//!   `Drop` ends the leader through its own process handle and waits for it
//!   again, at most [`LEADER_EXIT_WAIT`], so a broken job handle neither
//!   leaves the leader running nor blocks `Drop` without bound.
//! - A cleanup failure of `Drop` goes to stderr. A caller that must route it
//!   elsewhere calls `terminate` itself, which settles the job so `Drop`
//!   writes nothing: `QueryProcess` and the exec plugin's `ProcessGroup` send
//!   the failure to `query_process::report`, which holds it while the TUI
//!   draws.
//! - Windows only. [`only_thread`], the one decision that is not an OS call,
//!   is plain and tested on every OS.
//!
//! Why suspended: the Windows API for creating a process directly inside a
//! job (`PROC_THREAD_ATTRIBUTE_JOB_LIST`) is unstable in std, so the child is
//! created `CREATE_SUSPENDED`, assigned, and its single initial thread is
//! found with a Toolhelp snapshot and resumed.
use std::io;

/// The initial thread of a suspended child: the one thread it has. Any other
/// count means the snapshot is not of the process we created, so resuming
/// "a" thread would be a guess.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows spawn resumes a thread")
)]
fn only_thread(ids: &[u32]) -> io::Result<u32> {
    match ids {
        [id] => Ok(*id),
        _ => Err(io::Error::other(format!(
            "a suspended child must have exactly one thread, found {}",
            ids.len()
        ))),
    }
}

/// A failed attach can already have closed a kill-on-close job. In that
/// case the second kill can fail while the child is still exiting. Only
/// the bounded wait on the original process handle can confirm exit.
#[cfg(any(windows, test))]
fn abandon_after_kill<H>(
    error: io::Error,
    killed: io::Result<()>,
    handle: Option<H>,
    wait: impl FnOnce(H) -> io::Result<()>,
) -> io::Error {
    let waited = match handle {
        Some(handle) => wait(handle),
        None => Err(io::Error::other("no process handle")),
    };
    match (killed, waited) {
        (_, Ok(())) => error,
        (Ok(()), Err(wait)) => io::Error::other(format!(
            "{error}; could not confirm suspended child exit: {wait}"
        )),
        (Err(kill), Err(wait)) => io::Error::other(format!(
            "{error}; could not kill the suspended child: {kill}; could not confirm exit: {wait}"
        )),
    }
}

#[cfg(windows)]
pub use job::{Job, end_process, spawn};

#[cfg(windows)]
mod job {
    use super::only_thread;
    use std::{
        io, mem,
        os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle},
        ptr,
        sync::atomic::{AtomicBool, Ordering},
    };
    use tokio::process::{Child, Command};
    use windows_sys::Win32::{
        Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
                Thread32Next,
            },
            JobObjects::{
                AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
                SetInformationJobObject, TerminateJobObject,
            },
            Threading::{
                CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
                TerminateProcess, WaitForSingleObject,
            },
        },
    };

    /// How long a terminated group's leader may take to exit.
    pub const LEADER_EXIT_WAIT: u32 = 10_000;
    /// `ERROR_NO_MORE_FILES`: how Toolhelp ends an enumeration.
    const ERROR_NO_MORE_FILES: i32 = 18;

    pub struct Job {
        job: OwnedHandle,
        /// Our own handle to the leader, so waiting does not need the `Child`.
        leader: OwnedHandle,
        /// Set once `terminate` ran, before it acts, so `Drop` does not
        /// report it again.
        terminated: AtomicBool,
        /// Set once `terminate` succeeded: the leader has exited.
        settled: AtomicBool,
    }

    pub fn spawn(mut command: Command) -> io::Result<(Child, Job)> {
        command.creation_flags(CREATE_SUSPENDED).kill_on_drop(false);
        let mut child = command.spawn()?;
        match attach(&child) {
            Ok(job) => Ok((child, job)),
            Err(error) => Err(abandon(&mut child, error)),
        }
    }

    /// Ends a child that never ran, keeping the first error and adding what
    /// went wrong while ending it.
    fn abandon(child: &mut Child, error: io::Error) -> io::Error {
        super::abandon_after_kill(error, child.start_kill(), child.raw_handle(), |raw| {
            // SAFETY: the Child owns the handle for this whole call.
            wait_exited(unsafe { BorrowedHandle::borrow_raw(raw) })
        })
    }

    fn attach(child: &Child) -> io::Result<Job> {
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("new child has no PID"))?;
        let raw = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("new child has no process handle"))?;
        // SAFETY: the Child owns the handle while this borrow is used.
        let process = unsafe { BorrowedHandle::borrow_raw(raw) };
        let job = create_job()?;
        check(unsafe { AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle()) })?;
        let leader = process.try_clone_to_owned()?;
        resume(pid)?;
        Ok(Job {
            job,
            leader,
            terminated: AtomicBool::new(false),
            settled: AtomicBool::new(false),
        })
    }

    fn create_job() -> io::Result<OwnedHandle> {
        let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        let job = owned(raw)?;
        let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { mem::zeroed() };
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        check(unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                ptr::from_ref(&limits).cast(),
                mem::size_of_val(&limits) as u32,
            )
        })?;
        Ok(job)
    }

    fn resume(pid: u32) -> io::Result<()> {
        let thread = only_thread(&thread_ids(pid)?)?;
        let handle = owned(unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread) })?;
        // A fresh CREATE_SUSPENDED thread has a suspend count of one.
        match unsafe { ResumeThread(handle.as_raw_handle()) } {
            u32::MAX => Err(io::Error::last_os_error()),
            1 => Ok(()),
            count => Err(io::Error::other(format!(
                "the child's thread had suspend count {count}, expected 1"
            ))),
        }
    }

    /// The IDs of the threads that belong to `pid`.
    fn thread_ids(pid: u32) -> io::Result<Vec<u32>> {
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle that nothing else owns.
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry: THREADENTRY32 = unsafe { mem::zeroed() };
        entry.dwSize = mem::size_of::<THREADENTRY32>() as u32;
        let mut ids = Vec::new();
        let mut more = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) } != 0;
        while more {
            if entry.th32OwnerProcessID == pid {
                ids.push(entry.th32ThreadID);
            }
            more = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) } != 0;
        }
        let end = io::Error::last_os_error();
        match end.raw_os_error() {
            Some(ERROR_NO_MORE_FILES) => Ok(ids),
            _ => Err(end),
        }
    }

    fn owned(raw: HANDLE) -> io::Result<OwnedHandle> {
        if raw.is_null() {
            Err(io::Error::last_os_error())
        } else {
            // SAFETY: a valid handle that nothing else owns.
            Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
        }
    }

    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn wait_exited(process: BorrowedHandle<'_>) -> io::Result<()> {
        match unsafe { WaitForSingleObject(process.as_raw_handle(), LEADER_EXIT_WAIT) } {
            WAIT_OBJECT_0 => Ok(()),
            u32::MAX => Err(io::Error::last_os_error()),
            _ => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the process did not exit in time",
            )),
        }
    }

    /// Request termination on a borrowed process handle, then allow up to
    /// LEADER_EXIT_WAIT milliseconds for exit. An already exiting process
    /// may reject termination, so only the wait decides success.
    pub fn end_process(process: BorrowedHandle<'_>) -> io::Result<()> {
        let killed = check(unsafe { TerminateProcess(process.as_raw_handle(), 1) });
        wait_exited(process).map_err(|wait| match killed {
            Ok(()) => wait,
            Err(kill) => io::Error::new(
                wait.kind(),
                format!("could not terminate process: {kill}; could not confirm exit: {wait}"),
            ),
        })
    }

    impl Job {
        /// Puts a process that is still suspended into a new job whose handle
        /// closing kills every member. For a caller that created the process
        /// itself (ConPTY cannot use `spawn`) and resumes it after this
        /// returns. `process` needs `PROCESS_SET_QUOTA | PROCESS_TERMINATE`
        /// and `SYNCHRONIZE`, which `CreateProcessW`'s handle has.
        pub fn adopt(process: BorrowedHandle<'_>) -> io::Result<Job> {
            let job = create_job()?;
            check(unsafe {
                AssignProcessToJobObject(job.as_raw_handle(), process.as_raw_handle())
            })?;
            Ok(Job {
                job,
                leader: process.try_clone_to_owned()?,
                terminated: AtomicBool::new(false),
                settled: AtomicBool::new(false),
            })
        }

        /// Ends every member, then waits for the leader to have exited.
        /// Idempotent: a group that is already gone succeeds.
        pub fn terminate(&self) -> io::Result<()> {
            self.terminated.store(true, Ordering::Relaxed);
            check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })?;
            wait_exited(self.leader.as_handle())?;
            self.settled.store(true, Ordering::Relaxed);
            Ok(())
        }

        /// Ends the leader alone, through its own handle, then waits for it.
        /// The fallback when the job could not be terminated.
        fn end_leader(&self) -> io::Result<()> {
            end_process(self.leader.as_handle())
        }

        /// The process IDs now in the job.
        #[cfg(test)]
        pub fn members(&self) -> io::Result<Vec<u32>> {
            use windows_sys::Win32::{
                Foundation::ERROR_MORE_DATA,
                System::JobObjects::{
                    JOBOBJECT_BASIC_PROCESS_ID_LIST, JobObjectBasicProcessIdList,
                    QueryInformationJobObject,
                },
            };
            let list_offset = mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
            let mut capacity = 16;
            loop {
                // `usize` storage keeps the buffer aligned for the struct.
                let words = list_offset / mem::size_of::<usize>() + capacity;
                let mut buffer = vec![0usize; words];
                let ok = unsafe {
                    QueryInformationJobObject(
                        self.job.as_raw_handle(),
                        JobObjectBasicProcessIdList,
                        buffer.as_mut_ptr().cast(),
                        (words * mem::size_of::<usize>()) as u32,
                        ptr::null_mut(),
                    )
                };
                let header = buffer.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>();
                let (assigned, listed) = unsafe {
                    (
                        (*header).NumberOfAssignedProcesses as usize,
                        (*header).NumberOfProcessIdsInList as usize,
                    )
                };
                if ok != 0 {
                    let first = list_offset / mem::size_of::<usize>();
                    return Ok(buffer[first..first + listed]
                        .iter()
                        .map(|&pid| pid as u32)
                        .collect());
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(ERROR_MORE_DATA as i32) {
                    return Err(error);
                }
                capacity = assigned.max(capacity * 2);
            }
        }

        /// Whether `process` is in this job.
        #[cfg(test)]
        pub fn contains(&self, process: HANDLE) -> io::Result<bool> {
            use windows_sys::Win32::System::JobObjects::IsProcessInJob;
            let mut inside = 0;
            check(unsafe { IsProcessInJob(process, self.job.as_raw_handle(), &mut inside) })?;
            Ok(inside != 0)
        }

        /// Makes the next `terminate` fail at once: the job handle becomes a
        /// valid handle of the wrong type (the leader's process), so
        /// `TerminateJobObject` rejects it. Closing the real job here ends any
        /// member left, so call it only after the leader has been waited for.
        #[cfg(test)]
        pub fn break_job_handle(&mut self) -> io::Result<()> {
            self.job = self.leader.try_clone()?;
            Ok(())
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            if self.settled.load(Ordering::Relaxed) {
                return;
            }
            // Closing the job handle kills any member anyway; this also waits
            // for the leader and reports a failure to do so.
            let reported = self.terminated.load(Ordering::Relaxed);
            if !reported {
                match self.terminate() {
                    Ok(()) => return,
                    Err(error) => eprintln!("hamn: cannot terminate process job: {error}"),
                }
            }
            // The group was not ended, here or in an earlier `terminate`. End
            // the leader by its own handle so it does not outlive the job.
            // A caller that called `terminate` already reported the failure
            // and routes output itself (the TUI), so stay silent for it.
            if let Err(error) = self.end_leader()
                && !reported
            {
                eprintln!("hamn: cannot end the job's leader: {error}");
            }
        }
    }

    #[cfg(test)]
    mod windows_tests {
        use super::*;
        use std::time::Duration;

        const DEADLINE: Duration = Duration::from_secs(10);

        /// Reproduce the job closing during a failed attach, before resume.
        #[tokio::test]
        async fn windows_abandon_confirms_exit_after_the_job_closed() {
            let mut child = Command::new("cmd")
                .args(["/d", "/c", "exit 0"])
                .creation_flags(CREATE_SUSPENDED)
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            let job = create_job().unwrap();
            let raw = child.raw_handle().unwrap();
            // SAFETY: the job and child own both handles during assignment.
            check(unsafe { AssignProcessToJobObject(job.as_raw_handle(), raw) }).unwrap();
            drop(job);
            let result = abandon(&mut child, io::Error::from_raw_os_error(123));
            assert_eq!(result.raw_os_error(), Some(123), "{result}");
            assert!(
                child.try_wait().unwrap().is_some(),
                "child outlived abandon"
            );
        }

        /// The child is assigned before its thread is resumed, so it has been
        /// in the job since before its first instruction.
        #[tokio::test]
        async fn windows_job_child_is_in_the_job_before_it_runs() {
            let mut command = Command::new("cmd");
            command.args(["/c", "exit 0"]);
            let (mut child, job) = spawn(command).unwrap();
            let raw = child.raw_handle().expect("child is not yet waited for");
            assert!(job.contains(raw).unwrap());
            let status = tokio::time::timeout(DEADLINE, child.wait()).await;
            assert!(
                status
                    .expect("child did not exit in time")
                    .unwrap()
                    .success()
            );
        }

        /// A job handle that cannot terminate (query access only), so
        /// `TerminateJobObject` fails. The full handle is returned so the
        /// test, not `KILL_ON_JOB_CLOSE`, decides when the group closes.
        fn break_terminate(job: &mut Job) -> OwnedHandle {
            use windows_sys::Win32::{
                Foundation::DuplicateHandle, System::Threading::GetCurrentProcess,
            };
            // winnt.h; windows-sys puts it behind a feature Hamn does not enable.
            const JOB_OBJECT_QUERY: u32 = 0x0004;
            let mut weak = ptr::null_mut();
            check(unsafe {
                DuplicateHandle(
                    GetCurrentProcess(),
                    job.job.as_raw_handle(),
                    GetCurrentProcess(),
                    &mut weak,
                    JOB_OBJECT_QUERY,
                    0,
                    0,
                )
            })
            .unwrap();
            mem::replace(&mut job.job, owned(weak).unwrap())
        }

        /// Whether a terminate failure was reported by the caller first or
        /// met by `Drop` itself, dropping the job still ends the leader, in
        /// bounded time.
        #[tokio::test]
        async fn windows_job_drop_ends_the_leader_when_terminate_fails() {
            for caller_terminates_first in [true, false] {
                let mut command = Command::new("cmd");
                command.args(["/c", "ping -n 60 127.0.0.1 >nul"]);
                let (mut child, mut job) = spawn(command).unwrap();
                let full = break_terminate(&mut job);
                if caller_terminates_first {
                    assert!(job.terminate().is_err(), "a query-only handle terminated");
                }
                let started = std::time::Instant::now();
                drop(job);
                assert!(
                    started.elapsed() < DEADLINE,
                    "Drop took {:?}",
                    started.elapsed()
                );
                assert!(
                    child.try_wait().unwrap().is_some(),
                    "Drop returned before the leader exited (caller first: {caller_terminates_first})"
                );
                let status = tokio::time::timeout(DEADLINE, child.wait()).await;
                let status = status
                    .expect("the leader outlived the dropped job")
                    .unwrap();
                assert_eq!(
                    status.code(),
                    Some(1),
                    "caller first: {caller_terminates_first}"
                );
                drop(full);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{abandon_after_kill, only_thread};
    use std::io;

    #[test]
    fn windows_abandon_waits_after_a_failed_kill_and_keeps_the_attach_error() {
        let mut waited = false;
        let result = abandon_after_kill(
            io::Error::from_raw_os_error(123),
            Err(io::Error::other("kill failed")),
            Some(7),
            |handle| {
                assert_eq!(handle, 7);
                waited = true;
                Ok(())
            },
        );
        assert!(waited, "the failed kill skipped the exit wait");
        assert_eq!(result.raw_os_error(), Some(123));
    }

    #[test]
    fn windows_abandon_reports_a_missing_process_handle() {
        let result = abandon_after_kill(
            io::Error::other("attach failed"),
            Ok(()),
            None::<u32>,
            |_| panic!("no handle to wait on"),
        );
        let message = result.to_string();
        assert!(
            message.contains("attach failed") && message.contains("no process handle"),
            "{message}"
        );
    }

    #[test]
    fn windows_abandon_reports_a_timeout_even_after_a_failed_kill() {
        for kill_failed in [false, true] {
            let killed = if kill_failed {
                Err(io::Error::other("kill failed"))
            } else {
                Ok(())
            };
            let result =
                abandon_after_kill(io::Error::other("attach failed"), killed, Some(7), |_| {
                    Err(io::Error::new(io::ErrorKind::TimedOut, "exit timeout"))
                });
            let message = result.to_string();
            assert!(
                message.contains("attach failed") && message.contains("exit timeout"),
                "{message}"
            );
            assert_eq!(message.contains("kill failed"), kill_failed, "{message}");
        }
    }

    #[test]
    fn only_thread_requires_exactly_one() {
        assert!(only_thread(&[]).is_err());
        assert!(only_thread(&[7, 8]).is_err());
        assert_eq!(only_thread(&[7]).unwrap(), 7);
    }
}
