//! Private command input. On Unix the body is an unlinked file that the child
//! inherits as `/dev/fd/N`, so no named file survives cancellation. Windows
//! has no such descriptor path, so the body is a named file only the current
//! user can touch, removed when its [`InputFile`] drops or, after a crash, by
//! the next `attach`.
//!
//! Contract of [`attach`]:
//! - `body` is the complete content (bytes, no size limit beyond the disk).
//!   The returned path is readable by `command`'s child from the start. The
//!   caller keeps the returned [`InputFile`] alive until the child is done.
//! - Unix: unchanged; `InputFile` is the open `File`. Other OSes: `Unsupported`.
//! - Windows: first removes leftover `.hamn-input-<pid>-<seq>-<nonce>` files
//!   in the temp directory whose owner `<pid>` is gone (a failure is reported
//!   through `query_process::report`, so it is held while the TUI owns the
//!   screen, and never fails the attach), then creates a new file with a
//!   protected DACL granting only the current user. Dropping the `InputFile`
//!   deletes it; a failed deletion is silent (drop has no caller to tell) and
//!   the file is removed by a later `attach` once this process has exited.
//!   Not async: it does a few small file calls.
//! - Windows temp-directory paths that are not Unicode are rejected.
//!
//! Why not `FILE_FLAG_DELETE_ON_CLOSE`: Go's `syscall.Open` (kubectl) shares
//! only READ|WRITE, so it cannot open a delete-on-close file.
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(not(windows))]
use std::{fs::File, io};
#[cfg(unix)]
use std::{
    fs::OpenOptions,
    io::{Seek, SeekFrom, Write},
    os::fd::AsRawFd,
};

/// Keeps the command input alive; see the module contract.
#[cfg(not(windows))]
pub type InputFile = File;
#[cfg(windows)]
#[allow(
    unused_imports,
    reason = "callers infer the type; the name is part of the contract"
)]
pub use windows_input::{InputFile, attach};

/// Name prefix of every Windows input file.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows attach names files")
)]
const NAME_PREFIX: &str = ".hamn-input-";

/// `.hamn-input-<pid>-<seq>-<16 hex digits>`.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows attach names files")
)]
fn input_name(pid: u32, sequence: u64, nonce: u64) -> String {
    format!("{NAME_PREFIX}{pid}-{sequence}-{nonce:016x}")
}

/// The process that made an input file, or `None` when `name` is not exactly
/// the form [`input_name`] makes (so the sweep never touches foreign files).
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows sweep reads names")
)]
fn input_name_owner_pid(name: &str) -> Option<u32> {
    let mut parts = name.strip_prefix(NAME_PREFIX)?.split('-');
    let (pid, sequence, nonce) = (parts.next()?, parts.next()?, parts.next()?);
    // Canonical decimal only: `input_name` never writes leading zeros.
    let digits = |s: &str| {
        !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) && (s == "0" || !s.starts_with('0'))
    };
    let well_formed = parts.next().is_none()
        && digits(pid)
        && digits(sequence)
        && sequence.parse::<u64>().is_ok()
        && nonce.len() == 16
        && nonce
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if well_formed { pid.parse().ok() } else { None }
}

/// `ERROR_INVALID_PARAMETER`: what `OpenProcess` reports for a PID that
/// belongs to no process.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows sweep opens processes")
)]
const ERROR_INVALID_PARAMETER: i32 = 87;

/// Whether an input file's owner may still run when `OpenProcess` on its PID
/// failed with `error` (the raw OS error code, if any). Only "no such process"
/// settles it as gone; doubt (no access, anything else) counts as running so
/// a live owner's file is never swept.
#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows sweep opens processes")
)]
fn owner_may_run_after_open_failure(error: Option<i32>) -> bool {
    error != Some(ERROR_INVALID_PARAMETER)
}

/// Fails with `Unsupported`: a child inherits an unnamed file only through
/// a Unix descriptor (`/dev/fd/N`).
#[cfg(not(any(unix, windows)))]
pub fn attach(_: &mut tokio::process::Command, _: &[u8]) -> io::Result<(InputFile, String)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "unnamed command input is not supported on {}: it needs Unix descriptor inheritance",
            crate::platform::CURRENT.name()
        ),
    ))
}

/// Makes `body` readable by `command`'s child at the returned `/dev/fd/N`
/// path, from its start. The file is unlinked before `body` is written, and
/// only this child inherits its descriptor. Keep the returned file open until
/// the child has started.
#[cfg(unix)]
pub fn attach(
    command: &mut tokio::process::Command,
    body: &[u8],
) -> io::Result<(InputFile, String)> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(".hamn-input-{}-{sequence}", std::process::id()));
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    // Rust opens CLOEXEC; only this child's pre_exec will inherit the descriptor.
    std::fs::remove_file(path)?;
    file.write_all(body)?;
    file.seek(SeekFrom::Start(0))?;
    let fd = file.as_raw_fd();
    unsafe {
        command.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((file, format!("/dev/fd/{fd}")))
}

#[cfg(windows)]
mod windows_input {
    use super::{NAME_PREFIX, input_name, input_name_owner_pid, owner_may_run_after_open_failure};
    use crate::query_process::report;
    use std::{
        collections::hash_map::RandomState,
        ffi::c_void,
        fs::File,
        hash::{BuildHasher, Hasher},
        io,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle},
        },
        path::{Path, PathBuf},
        ptr,
        sync::atomic::{AtomicU64, Ordering},
    };
    use windows_sys::Win32::{
        Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree, WAIT_OBJECT_0},
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL},
        System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_SYNCHRONIZE,
            WaitForSingleObject,
        },
    };

    /// Fresh names tried before giving up on name collisions.
    const CREATE_ATTEMPTS: u32 = 4;

    /// The named input file; dropping it deletes the file.
    pub struct InputFile {
        path: PathBuf,
    }

    impl Drop for InputFile {
        fn drop(&mut self) {
            // A failure (the child may still hold the file open) is left
            // silent: drop has no caller to report to, printing would land on
            // the TUI screen, and the next `attach` of any Hamn process sweeps
            // the file once this process has exited.
            let _ = std::fs::remove_file(&self.path);
        }
    }

    pub fn attach(_: &mut tokio::process::Command, body: &[u8]) -> io::Result<(InputFile, String)> {
        attach_in(&std::env::temp_dir(), body)
    }

    /// `attach` with the directory as a parameter so tests keep to their own.
    fn attach_in(dir: &Path, body: &[u8]) -> io::Result<(InputFile, String)> {
        sweep(dir);
        let sid = user_sid_string()?;
        for _ in 0..CREATE_ATTEMPTS {
            let path = dir.join(input_name(
                std::process::id(),
                next_sequence(),
                random_nonce(),
            ));
            let mut file = match create_private(&path, &sid) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            let input = InputFile { path };
            // Close before any early return: `input` drops first otherwise,
            // and a share-mode-0 handle would block deleting the file.
            let written = io::Write::write_all(&mut file, body);
            drop(file);
            written?;
            let text = input.path.to_str().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the temp directory path is not Unicode",
                )
            })?;
            let text = text.to_owned();
            return Ok((input, text));
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "no unused command input name",
        ))
    }

    fn next_sequence() -> u64 {
        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        SEQUENCE.fetch_add(1, Ordering::Relaxed)
    }

    /// 64 bits from the OS-seeded hasher keys; the name only has to be unused
    /// (`CREATE_NEW` enforces that), not secret.
    fn random_nonce() -> u64 {
        RandomState::new().build_hasher().finish()
    }

    /// Removes input files in `dir` whose owner process is gone. Failures are
    /// reported and skipped: the sweep is housekeeping, not a precondition.
    fn sweep(dir: &Path) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                return report(format!(
                    "could not list {} for stale command input: {error}",
                    dir.display()
                ));
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    report(format!(
                        "could not read an entry of {}: {error}",
                        dir.display()
                    ));
                    continue;
                }
            };
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .filter(|n| n.starts_with(NAME_PREFIX))
                .and_then(input_name_owner_pid)
            else {
                continue;
            };
            if pid == std::process::id() || process_exists(pid) {
                continue;
            }
            if let Err(error) = std::fs::remove_file(entry.path())
                && error.kind() != io::ErrorKind::NotFound
            {
                report(format!(
                    "could not remove stale command input {}: {error}",
                    entry.path().display()
                ));
            }
        }
    }

    /// Whether `pid` is a running process. Doubtful cases (no access, other
    /// errors) count as running, so a live owner's file is never swept.
    fn process_exists(pid: u32) -> bool {
        // `OpenProcess` also rejects PID 0 (System Idle) with the same error.
        if pid == 0 {
            return true;
        }
        // SAFETY: plain call; the result is checked.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        if handle.is_null() {
            return owner_may_run_after_open_failure(io::Error::last_os_error().raw_os_error());
        }
        // SAFETY: `handle` is a new handle this function owns.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        // SAFETY: the handle is valid for the call.
        unsafe { WaitForSingleObject(handle.as_raw_handle(), 0) != WAIT_OBJECT_0 }
    }

    /// Creates `path` (it must not exist) with a protected DACL that allows
    /// only `sid` full access: no inherited entries, nothing for others.
    fn create_private(path: &Path, sid: &str) -> io::Result<File> {
        let sddl: Vec<u16> = format!("D:P(A;;FA;;;{sid})\0").encode_utf16().collect();
        let mut descriptor: *mut c_void = ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; `descriptor` receives a LocalAlloc block.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        })?;
        let _free = LocalBlock(descriptor);
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor,
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` is NUL-terminated and `attributes` outlives the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                0,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `handle` is a new, owned file handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    /// A `LocalAlloc` block released on drop.
    struct LocalBlock(*mut c_void);
    impl Drop for LocalBlock {
        fn drop(&mut self) {
            // SAFETY: the block came from a Win32 call that documents `LocalFree`.
            unsafe { LocalFree(self.0) };
        }
    }

    pub(super) fn check(result: i32) -> io::Result<()> {
        if result == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// The current user's `TOKEN_USER` record, in 8-byte-aligned storage. The
    /// SID it points to lives inside the same buffer.
    pub(super) fn token_user() -> io::Result<Vec<u64>> {
        let mut token = ptr::null_mut();
        // SAFETY: the pseudo handle is always valid; `token` receives a new handle.
        check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
        // SAFETY: `token` is a new handle this function owns.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let mut needed = 0;
        // SAFETY: a zero-length probe; it fails and reports the size.
        unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                ptr::null_mut(),
                0,
                &mut needed,
            )
        };
        if needed == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
        // SAFETY: the buffer holds at least `needed` bytes.
        check(unsafe {
            GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buffer.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        })?;
        Ok(buffer)
    }

    /// The SID of a [`token_user`] buffer.
    pub(super) fn sid_of(buffer: &[u64]) -> *mut c_void {
        // SAFETY: the buffer is aligned and was filled with a TOKEN_USER.
        unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn user_sid_string() -> io::Result<String> {
        let buffer = token_user()?;
        let mut text = ptr::null_mut();
        // SAFETY: the SID is valid while `buffer` lives; `text` receives a LocalAlloc block.
        check(unsafe { ConvertSidToStringSidW(sid_of(&buffer), &mut text) })?;
        let _free = LocalBlock(text.cast());
        // SAFETY: `text` is NUL-terminated.
        let units = unsafe {
            let mut length = 0;
            while *text.add(length) != 0 {
                length += 1;
            }
            std::slice::from_raw_parts(text, length)
        };
        String::from_utf16(units).map_err(io::Error::other)
    }

    #[cfg(test)]
    mod windows_tests {
        use super::*;
        use std::time::Duration;
        use windows_sys::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
            DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetFileSecurityW,
            GetSecurityDescriptorControl, GetSecurityDescriptorDacl, SE_DACL_PROTECTED,
        };

        const DEADLINE: Duration = Duration::from_secs(10);

        /// A directory of the test's own, removed on success and failure.
        struct TestDir(PathBuf);
        impl TestDir {
            fn new() -> Self {
                let dir = std::env::temp_dir().join(format!(
                    "hamn-command-input-test-{}-{:016x}",
                    std::process::id(),
                    random_nonce()
                ));
                std::fs::create_dir(&dir).unwrap();
                Self(dir)
            }
        }
        impl Drop for TestDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        #[tokio::test]
        async fn windows_command_input_is_readable_by_child() {
            let dir = TestDir::new();
            let body = b"{\"kind\":\"DeleteOptions\",\n\"preconditions\":{\"uid\":\"u-1\"}}";
            let (input, path) = attach_in(&dir.0, body).unwrap();
            let mut command = tokio::process::Command::new("cmd");
            command.args(["/d", "/c", "type", &path]);
            let output = tokio::time::timeout(DEADLINE, command.output())
                .await
                .unwrap()
                .unwrap();
            drop(input);
            assert!(
                output.status.success(),
                "{:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(output.stdout, body);
        }

        #[test]
        fn windows_command_input_is_removed_when_dropped() {
            let dir = TestDir::new();
            let (input, path) = attach_in(&dir.0, b"x").unwrap();
            assert!(Path::new(&path).exists());
            drop(input);
            assert!(!Path::new(&path).exists());
            assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
        }

        #[test]
        fn windows_command_input_is_private() {
            let dir = TestDir::new();
            let (_input, path) = attach_in(&dir.0, b"x").unwrap();
            let user = token_user().unwrap();
            let wide: Vec<u16> = Path::new(&path)
                .as_os_str()
                .encode_wide()
                .chain([0])
                .collect();
            let mut needed = 0;
            // SAFETY: a zero-length probe reports the size.
            unsafe {
                GetFileSecurityW(
                    wide.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    ptr::null_mut(),
                    0,
                    &mut needed,
                )
            };
            let mut descriptor = vec![0u64; (needed as usize).div_ceil(8).max(1)];
            // SAFETY: the buffer holds `needed` bytes.
            check(unsafe {
                GetFileSecurityW(
                    wide.as_ptr(),
                    DACL_SECURITY_INFORMATION,
                    descriptor.as_mut_ptr().cast(),
                    needed,
                    &mut needed,
                )
            })
            .unwrap();
            let descriptor = descriptor.as_mut_ptr().cast::<c_void>();
            let (mut control, mut revision) = (0u16, 0u32);
            // SAFETY: `descriptor` is a valid security descriptor.
            check(unsafe { GetSecurityDescriptorControl(descriptor, &mut control, &mut revision) })
                .unwrap();
            assert_ne!(control & SE_DACL_PROTECTED, 0, "DACL must not inherit");
            let (mut present, mut defaulted, mut acl): (i32, i32, *mut ACL) =
                (0, 0, ptr::null_mut());
            // SAFETY: as above.
            check(unsafe {
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted)
            })
            .unwrap();
            assert!(
                present != 0 && !acl.is_null(),
                "a missing DACL grants everyone access"
            );
            let mut size = ACL_SIZE_INFORMATION {
                AceCount: 0,
                AclBytesInUse: 0,
                AclBytesFree: 0,
            };
            // SAFETY: `size` is the structure of `AclSizeInformation`.
            check(unsafe {
                GetAclInformation(
                    acl,
                    (&raw mut size).cast(),
                    size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            })
            .unwrap();
            assert_eq!(size.AceCount, 1);
            let mut ace: *mut c_void = ptr::null_mut();
            // SAFETY: index 0 exists (one entry).
            check(unsafe { GetAce(acl, 0, &mut ace) }).unwrap();
            // SAFETY: `ace` points to an ACE whose first field is the header.
            assert_eq!(
                unsafe { (*ace.cast::<ACE_HEADER>()).AceType },
                0,
                "must be an allow entry"
            );
            // SAFETY: an allow entry; its SID starts at `SidStart`.
            let sid =
                unsafe { (&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast::<c_void>() };
            // SAFETY: both pointers are valid SIDs.
            assert_ne!(
                unsafe { EqualSid(sid, sid_of(&user)) },
                0,
                "the one entry must be the current user"
            );
        }

        /// Reaps `child`, failing the test if it has not exited within
        /// `DEADLINE` (a plain `wait` would hang the suite instead). A child
        /// past the deadline is killed first: `Child` does not kill on drop.
        fn wait_within_deadline(child: &mut std::process::Child) {
            let millis = u32::try_from(DEADLINE.as_millis()).unwrap();
            // SAFETY: the handle stays valid while `child` lives.
            let state = unsafe { WaitForSingleObject(child.as_raw_handle(), millis) };
            if state != WAIT_OBJECT_0 {
                let _ = child.kill();
                panic!("child did not exit within {DEADLINE:?}");
            }
            child.wait().unwrap();
        }

        #[test]
        fn windows_command_input_sweeps_inputs_of_dead_processes() {
            let dir = TestDir::new();
            let mut child = std::process::Command::new("cmd")
                .args(["/d", "/c", "exit", "0"])
                .spawn()
                .unwrap();
            let dead = child.id();
            wait_within_deadline(&mut child);
            let stale = dir.0.join(input_name(dead, 0, 1));
            let mine = dir.0.join(input_name(std::process::id(), 9999, 2));
            let foreign = dir.0.join(".hamn-input-not-ours");
            // A running process other than ours owns this one.
            let mut live = std::process::Command::new("cmd")
                .args(["/d", "/c", "more"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            let live_file = dir.0.join(input_name(live.id(), 0, 3));
            for path in [&stale, &mine, &foreign, &live_file] {
                std::fs::write(path, b"x").unwrap();
            }
            let (input, path) = attach_in(&dir.0, b"y").unwrap();
            assert!(!stale.exists(), "a dead owner's file must be swept");
            assert!(mine.exists(), "this process's other file must stay");
            assert!(foreign.exists(), "a name outside the pattern must stay");
            assert!(live_file.exists(), "a running owner's file must stay");
            live.kill().unwrap();
            wait_within_deadline(&mut live);
            assert!(Path::new(&path).exists());
            drop(input);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    #[tokio::test]
    async fn inherited_body_remains_readable_without_a_named_file() {
        use std::os::unix::fs::MetadataExt;
        let mut command = tokio::process::Command::new("/bin/cat");
        let (input, path) = attach(&mut command, b"private delete preconditions").unwrap();
        assert_eq!(input.metadata().unwrap().nlink(), 0);
        command.arg(path);
        let output = command.output().await.unwrap();
        drop(input);
        assert!(output.status.success(), "{:?}", output.stderr);
        assert_eq!(output.stdout, b"private delete preconditions");
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;
    #[test]
    fn input_name_parses_owner_pid() {
        assert_eq!(
            input_name_owner_pid(&input_name(4242, 7, 0xdead_beef_0123_4567)),
            Some(4242)
        );
        assert_eq!(
            input_name_owner_pid(&input_name(u32::MAX, u64::MAX, 0)),
            Some(u32::MAX)
        );
        for foreign in [
            "",
            ".hamn-input-",
            ".hamn-input-12",
            ".hamn-input-12-3",
            ".hamn-input-07-3-0123456789abcdef", // leading zero
            ".hamn-input-7-003-0123456789abcdef",
            ".hamn-input-1-18446744073709551616-0123456789abcdef", // seq overflows u64
            ".hamn-input-12-3-0123456789abcdef-x",                 // extra field
            ".hamn-input-x-3-0123456789abcdef",                    // pid not a number
            ".hamn-input--3-0123456789abcdef",                     // empty pid
            ".hamn-input-12-3-0123456789abcde",                    // nonce too short
            ".hamn-input-12-3-0123456789abcdeg",                   // nonce not hex
            ".hamn-input-12-3-0123456789ABCDEF",                   // we only write lowercase
            ".hamn-input-4294967296-3-0123456789abcdef",           // pid overflows u32
            "hamn-input-12-3-0123456789abcdef",                    // wrong prefix
            ".hamn-output-12-3-0123456789abcdef",
        ] {
            assert_eq!(input_name_owner_pid(foreign), None, "{foreign:?}");
        }
    }

    #[test]
    fn open_failure_counts_as_running_unless_no_such_process() {
        // ERROR_INVALID_PARAMETER (87): no process has this PID.
        assert!(!owner_may_run_after_open_failure(Some(87)));
        // ERROR_ACCESS_DENIED (5): another user's live process.
        assert!(owner_may_run_after_open_failure(Some(5)));
        // Any other code, zero, or no code at all is doubt.
        for doubtful in [Some(0), Some(6), Some(-1), Some(i32::MAX), None] {
            assert!(owner_may_run_after_open_failure(doubtful), "{doubtful:?}");
        }
    }
}
