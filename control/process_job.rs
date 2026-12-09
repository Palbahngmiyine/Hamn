//! A Windows Job Object that owns a child and everything it starts.
//!
//! Contract:
//! - [`spawn`] starts `command` suspended, assigns it to a new job whose
//!   handle closing kills every member (`KILL_ON_JOB_CLOSE`), and only then
//!   resumes it, so the child runs no code outside the job. It returns the
//!   tokio [`Child`] (its pipes and exit status work as usual) and the
//!   [`Job`]. The caller must not set `creation_flags`: `spawn` replaces
//!   them. A failed assignment or resume terminates and waits for the child,
//!   then returns the error; the child has run nothing.
//! - Dropping or [`Job::terminate`]ing the [`Job`] ends the whole group, then
//!   waits (at most [`LEADER_EXIT_WAIT`]) until the leader has exited.
//!   Descendants end shortly after; they are not waited for.
//! - A cleanup failure of `Drop` goes to stderr. A caller that must route it
//!   elsewhere (the TUI) calls `terminate` itself, which settles the job.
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

#[cfg(windows)]
pub use job::{Job, spawn};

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
                WaitForSingleObject,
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
        /// Set once `terminate` ran, so `Drop` does not report it again.
        terminated: AtomicBool,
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
        let ended = child.start_kill().and_then(|()| match child.raw_handle() {
            // SAFETY: the Child owns the handle for this whole call.
            Some(raw) => wait_exited(unsafe { BorrowedHandle::borrow_raw(raw) }),
            None => Ok(()),
        });
        match ended {
            Ok(()) => error,
            Err(cleanup) => io::Error::other(format!(
                "{error}; also could not end the suspended child: {cleanup}"
            )),
        }
    }

    fn attach(child: &Child) -> io::Result<Job> {
        let pid = child
            .id()
            .ok_or_else(|| io::Error::other("new child has no PID"))?;
        let raw = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("new child has no process handle"))?;
        // SAFETY: the Child owns the handle while this borrow is used.
        let job = Job::adopt(unsafe { BorrowedHandle::borrow_raw(raw) })?;
        // Closing the job handle alone kills the child, as before `adopt`;
        // `Drop` must not also terminate and wait.
        resume(pid).inspect_err(|_| job.terminated.store(true, Ordering::Relaxed))?;
        Ok(job)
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
            })
        }

        /// Ends every member, then waits for the leader to have exited.
        /// Idempotent: a group that is already gone succeeds.
        pub fn terminate(&self) -> io::Result<()> {
            self.terminated.store(true, Ordering::Relaxed);
            check(unsafe { TerminateJobObject(self.job.as_raw_handle(), 1) })?;
            wait_exited(self.leader.as_handle())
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
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // Closing the job handle kills any member anyway; this also waits
            // for the leader and reports a failure to do so.
            if !self.terminated.load(Ordering::Relaxed)
                && let Err(error) = self.terminate()
            {
                eprintln!("hamn: cannot terminate process job: {error}");
            }
        }
    }

    #[cfg(test)]
    mod windows_tests {
        use super::*;

        /// The child is assigned before its thread is resumed, so it has been
        /// in the job since before its first instruction.
        #[tokio::test]
        async fn windows_job_child_is_in_the_job_before_it_runs() {
            let mut command = Command::new("cmd");
            command.args(["/c", "exit 0"]);
            let (mut child, job) = spawn(command).unwrap();
            let raw = child.raw_handle().expect("child is not yet waited for");
            assert!(job.contains(raw).unwrap());
            assert!(child.wait().await.unwrap().success());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::only_thread;

    #[test]
    fn only_thread_requires_exactly_one() {
        assert!(only_thread(&[]).is_err());
        assert!(only_thread(&[7, 8]).is_err());
        assert_eq!(only_thread(&[7]).unwrap(), 7);
    }
}
