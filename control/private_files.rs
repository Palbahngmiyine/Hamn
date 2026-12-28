//! Files that only this user reads: the preferences of the TUI and the records
//! of services. How such a file is read, replaced and locked, and nothing of
//! what is in it.
//!
//! - A file, a lock file or its folder that is not private is refused with
//!   `InvalidData`: it has another owner, others may read it (or change the
//!   folder), or it is a link, has a second name or is no regular file. Links
//!   are never followed, but only the last folder is looked at.
//! - A reader finds the old or the new content as a whole and needs no lock.
//! - Every call blocks for the disk and for nothing else.
#[cfg(unix)]
use std::os::{
    fd::AsRawFd,
    unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
};
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};
#[cfg(any(unix, windows))]
use std::io::Write;

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "not a private file of this user in a folder that only this user can change",
    )
}

/// `Ok(None)`: there is no such file, or not even its folder. A file of more
/// than `cap` bytes is refused as well.
pub fn read(path: &Path, cap: usize) -> io::Result<Option<Vec<u8>>> {
    let Some(file) = open(path, cap as u64)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    // It may have grown since `open` looked.
    file.take(cap as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > cap {
        return Err(invalid());
    }
    Ok(Some(bytes))
}

/// A new file beside `path` for its new content, for this call alone. `create`
/// fails when the file exists: a process with this number may have left it at a
/// crash, or someone else may have planted it, so another name is tried.
fn temporary(path: &Path, create: impl Fn(&Path) -> io::Result<File>) -> io::Result<(PathBuf, File)> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let stem = path.file_stem().ok_or_else(invalid)?.to_string_lossy();
    loop {
        let temp = path.with_file_name(format!(
            ".{stem}-{}-{}.tmp",
            std::process::id(),
            SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        match create(&temp) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            result => return result.map(|file| (temp, file)),
        }
    }
}

/// The lock of a file that stays: removing it would let two hold the lock, one
/// of the old file and one of the new. Held until this is dropped, also when a
/// child was forked meanwhile. Two in one process exclude each other too.
#[derive(Debug)]
pub struct Lock(File);

// Unix and Windows each check owner, link count and no-follow before touching
// a file (the Windows checks are in `windows_files`). Rather than read or
// write one without them, every access fails on any other platform.
#[cfg(not(any(unix, windows)))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "private files are not supported on {}: their safety checks need Unix or Windows file ownership",
            crate::platform::CURRENT.name()
        ),
    )
}
#[cfg(not(any(unix, windows)))]
pub fn try_lock(_: &Path) -> io::Result<Option<Lock>> {
    Err(unsupported())
}
#[cfg(not(any(unix, windows)))]
fn open(_: &Path, _: u64) -> io::Result<Option<File>> {
    Err(unsupported())
}
#[cfg(not(any(unix, windows)))]
pub fn replace(_: &Path, _: &[u8]) -> io::Result<()> {
    Err(unsupported())
}
#[cfg(not(any(unix, windows)))]
pub fn remove(_: &Path) -> io::Result<()> {
    Err(unsupported())
}

/// Windows trust decisions that need no Windows API, so this Mac can test them.
/// A file or its directory is trusted only if its owner is exactly
/// the current process token's user SID (an Administrators-group owner is not
/// accepted), the file has one link, and neither is a reparse point.
#[cfg(any(windows, test))]
pub mod trust {
    pub const ATTRIBUTE_DIRECTORY: u32 = 0x10;
    pub const ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    pub fn owner_is_user(owner: &[u8], user: &[u8]) -> bool {
        !user.is_empty() && owner == user
    }
    pub fn single_link(links: u32) -> bool {
        links == 1
    }
    /// A reparse point (symbolic link, junction, cloud placeholder) is never
    /// followed or trusted, and the kind must match what the caller expects.
    pub fn plain_kind(attributes: u32, directory: bool) -> bool {
        attributes & ATTRIBUTE_REPARSE_POINT == 0
            && (attributes & ATTRIBUTE_DIRECTORY != 0) == directory
    }

    /// Who an access-control entry names, relative to the current user. SYSTEM
    /// and Administrators are trusted like root is on Unix, where the mode
    /// bits do not bind root either; every other SID is `Other`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Principal {
        User,
        System,
        Administrators,
        Other,
    }
    /// One ACCESS_ALLOWED entry: whom it names and the access mask it grants.
    pub type Grant = (Principal, u32);

    // Access-mask bits (winnt.h) that let a principal change a directory or
    // what it contains. `windows_files` asserts these equal windows-sys.
    pub const FILE_ADD_FILE: u32 = 0x2; // FILE_WRITE_DATA on a file
    pub const FILE_ADD_SUBDIRECTORY: u32 = 0x4; // FILE_APPEND_DATA on a file
    pub const FILE_WRITE_EA: u32 = 0x10;
    pub const FILE_DELETE_CHILD: u32 = 0x40;
    pub const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    pub const DELETE: u32 = 0x1_0000;
    pub const WRITE_DAC: u32 = 0x4_0000;
    pub const WRITE_OWNER: u32 = 0x8_0000;
    pub const GENERIC_WRITE: u32 = 0x4000_0000;
    pub const GENERIC_ALL: u32 = 0x1000_0000;
    pub const DIRECTORY_WRITE_MASK: u32 = FILE_ADD_FILE
        | FILE_ADD_SUBDIRECTORY
        | FILE_WRITE_EA
        | FILE_DELETE_CHILD
        | FILE_WRITE_ATTRIBUTES
        | DELETE
        | WRITE_DAC
        | WRITE_OWNER
        | GENERIC_WRITE
        | GENERIC_ALL;

    pub const SYSTEM_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0]; // S-1-5-18
    pub const ADMINISTRATORS_SID: [u8; 16] =
        [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 0x02, 0, 0]; // S-1-5-32-544

    /// The current user wins over the well-known SIDs, so a process running
    /// as SYSTEM treats SYSTEM as itself.
    pub fn classify(sid: &[u8], user: &[u8]) -> Principal {
        if owner_is_user(sid, user) {
            Principal::User
        } else if sid == SYSTEM_SID {
            Principal::System
        } else if sid == ADMINISTRATORS_SID {
            Principal::Administrators
        } else {
            Principal::Other
        }
    }

    /// A lock or document file is private when no other principal has any
    /// allow entry (the Unix `mode & 0o077 == 0`). `None` is a NULL DACL,
    /// which grants everyone full access, so it is not private; an empty
    /// `Some` list denies everyone and is.
    pub fn file_dacl_is_private(dacl: Option<&[Grant]>) -> bool {
        dacl.is_some_and(|grants| grants.iter().all(|(who, _)| *who != Principal::Other))
    }

    /// A directory is safe when no other principal can write to it or change
    /// its permissions (the Unix `mode & 0o022 == 0`). Read and traverse
    /// access for others is allowed, as on Unix.
    pub fn directory_dacl_blocks_others(dacl: Option<&[Grant]>) -> bool {
        dacl.is_some_and(|grants| {
            grants
                .iter()
                .all(|(who, mask)| *who != Principal::Other || mask & DIRECTORY_WRITE_MASK == 0)
        })
    }
}
#[cfg(unix)]
fn directory(path: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.mode() & 0o022 != 0
    {
        return Err(invalid());
    }
    Ok(())
}
#[cfg(unix)]
fn open_directory(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}
/// Creates the folder of `path`, but not one above it, and checks it.
#[cfg(unix)]
fn private_parent(path: &Path) -> io::Result<&Path> {
    let parent = path.parent().ok_or_else(invalid)?;
    match fs::DirBuilder::new().mode(0o700).create(parent) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    directory(parent)?;
    Ok(parent)
}
/// The refusal of `open(2)` for a link, or for a folder in place of a lock file.
#[cfg(unix)]
fn opened(result: io::Result<File>) -> io::Result<File> {
    result.map_err(|error| match error.raw_os_error() {
        Some(libc::ELOOP | libc::EISDIR) => invalid(),
        _ => error,
    })
}
#[cfg(unix)]
fn verify(metadata: &fs::Metadata, max_len: u64) -> io::Result<()> {
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
        || metadata.len() > max_len
    {
        return Err(invalid());
    }
    Ok(())
}
#[cfg(unix)]
impl Drop for Lock {
    fn drop(&mut self) {
        // Another thread may fork a PTY child while this descriptor is open.
        // CLOEXEC closes it at exec, but cannot release an inherited flock
        // before exec. End our critical section explicitly on the shared open
        // file description so an unrelated child cannot keep the lock.
        loop {
            if unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            assert_eq!(
                error.kind(),
                io::ErrorKind::Interrupted,
                "cannot unlock a private file: {error}"
            );
        }
    }
}
/// Creates the lock file, which has to be empty, and its folder when they are
/// not there. `Ok(None)`: someone else holds the lock.
#[cfg(unix)]
pub fn try_lock(path: &Path) -> io::Result<Option<Lock>> {
    private_parent(path)?;
    let file = opened(
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(path),
    )?;
    verify(&file.metadata()?, 0)?;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(Some(Lock(file)));
        }
        let error = io::Error::last_os_error();
        match error.kind() {
            io::ErrorKind::Interrupted => {}
            io::ErrorKind::WouldBlock => return Ok(None),
            _ => return Err(error),
        }
    }
}
/// Opens and checks a file of at most `max_len` bytes to read.
#[cfg(unix)]
fn open(path: &Path, max_len: u64) -> io::Result<Option<File>> {
    match directory(path.parent().ok_or_else(invalid)?) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    }
    loop {
        let file = match opened(
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
                .open(path),
        ) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        // Without a name: `replace` or `remove` came in between, and what is
        // at `path` now is the answer.
        let metadata = file.metadata()?;
        if metadata.nlink() > 0 {
            verify(&metadata, max_len)?;
            return Ok(Some(file));
        }
    }
}
/// After a crash the file has its old or its new content as a whole. Creates
/// its folder when that is not there. What was at `path` is not looked at: a
/// link there is replaced, not followed.
#[cfg(unix)]
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // Opening the directory first keeps the durability check tied to this directory.
    let dir = open_directory(private_parent(path)?)?;
    let (temp, mut output) = temporary(path, |temp| {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(temp)
    })?;
    let result = (|| {
        output.write_all(bytes)?;
        output.sync_all()?;
        fs::rename(&temp, path)?;
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// Absent is success, also without a folder; the file is gone after a crash
/// too. What it was is not looked at: a link is removed, not what it names.
#[cfg(unix)]
#[cfg_attr(target_os = "macos", allow(dead_code, reason = "only services on the other systems remove a record"))]
pub fn remove(path: &Path) -> io::Result<()> {
    let parent = path.parent().ok_or_else(invalid)?;
    match directory(parent) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result?,
    }
    let dir = open_directory(parent)?;
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        result => result?,
    }
    // Also for an absent one: an earlier call may have ended before this.
    dir.sync_all()
}

/// Windows file access. Every handle is opened without
/// following a reparse point, then judged from the handle itself (attributes,
/// link count, owner SID, and the DACL: a file may name only the user, SYSTEM
/// and Administrators; a directory may give others no write access), so the
/// answer cannot change between check and use.
#[cfg(windows)]
pub mod windows_files {
    use super::{invalid, trust};
    use std::{
        fs::File,
        io,
        mem::zeroed,
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle},
        },
        path::Path,
        ptr::{null, null_mut},
        slice,
    };
    use windows_sys::Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER,
            ERROR_LOCK_VIOLATION, ERROR_NOT_SUPPORTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
            INVALID_HANDLE_VALUE, LocalFree,
        },
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetLengthSid, IsValidSid,
            OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES,
            TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            FileRenameInfoEx, GetFileInformationByHandle, LOCKFILE_EXCLUSIVE_LOCK,
            LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, MOVEFILE_REPLACE_EXISTING,
            MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS, OPEN_EXISTING, READ_CONTROL,
            SetFileInformationByHandle, UnlockFileEx,
        },
        System::{
            IO::OVERLAPPED,
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    // The pure decisions use these literals so this Mac can test them; keep
    // them equal to the Windows definitions.
    const _: () = {
        assert!(
            trust::ATTRIBUTE_DIRECTORY
                == windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY
        );
        assert!(
            trust::ATTRIBUTE_REPARSE_POINT
                == windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        );
        use windows_sys::Win32::{Foundation, Storage::FileSystem as Fs};
        assert!(trust::FILE_ADD_FILE == Fs::FILE_ADD_FILE);
        assert!(trust::FILE_ADD_SUBDIRECTORY == Fs::FILE_ADD_SUBDIRECTORY);
        assert!(trust::FILE_WRITE_EA == Fs::FILE_WRITE_EA);
        assert!(trust::FILE_DELETE_CHILD == Fs::FILE_DELETE_CHILD);
        assert!(trust::FILE_WRITE_ATTRIBUTES == Fs::FILE_WRITE_ATTRIBUTES);
        assert!(trust::DELETE == Fs::DELETE);
        assert!(trust::WRITE_DAC == Fs::WRITE_DAC);
        assert!(trust::WRITE_OWNER == Fs::WRITE_OWNER);
        assert!(trust::GENERIC_WRITE == Foundation::GENERIC_WRITE);
        assert!(trust::GENERIC_ALL == Foundation::GENERIC_ALL);
    };

    // ACE_HEADER.AceType values (winnt.h). Callback ACEs have the plain
    // layout plus a condition that can only narrow the grant, so they count
    // in full. The object and compound allow types lay the SID out
    // differently and are refused rather than guessed at.
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_ALLOWED_COMPOUND_ACE_TYPE: u8 = 4;
    const ACCESS_ALLOWED_OBJECT_ACE_TYPE: u8 = 5;
    const ACCESS_ALLOWED_CALLBACK_ACE_TYPE: u8 = 9;
    const ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE: u8 = 11;

    // FILE_RENAME_INFO.Flags (winioctl.h; not in windows-sys 0.61).
    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;

    pub const READ: u32 = GENERIC_READ;
    pub const WRITE: u32 = GENERIC_WRITE;
    /// A temporary file that is written, then renamed by handle.
    pub const WRITE_DELETE: u32 = GENERIC_WRITE | DELETE;
    pub const NEW: u32 = CREATE_NEW;
    pub const OPEN_OR_CREATE: u32 = OPEN_ALWAYS;
    pub const EXISTING: u32 = OPEN_EXISTING;

    /// The current process token's user. `bytes` is the SID itself, for exact
    /// comparison; `text` is its `S-1-...` form, for security descriptors.
    pub struct User {
        pub bytes: Vec<u8>,
        pub text: String,
    }

    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            // SAFETY: the handle came from OpenProcessToken and is closed once.
            unsafe { CloseHandle(self.0) };
        }
    }

    /// Copies a SID out of memory Windows owns. SAFETY: `sid` is null or a
    /// pointer to a SID that stays valid for the call.
    unsafe fn sid_bytes(sid: PSID) -> io::Result<Vec<u8>> {
        // SAFETY: IsValidSid accepts any pointer value; it rejects null.
        if sid.is_null() || unsafe { IsValidSid(sid) } == 0 {
            return Err(invalid());
        }
        // SAFETY: the SID is valid, so GetLengthSid bytes are readable.
        Ok(unsafe { slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize) }.to_vec())
    }

    pub fn current_user() -> io::Result<User> {
        let mut raw: HANDLE = null_mut();
        // SAFETY: `raw` is a valid out pointer.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Token(raw);
        let mut length = 0u32;
        // SAFETY: a zero-length query only reports the size the call needs.
        unsafe {
            windows_sys::Win32::Security::GetTokenInformation(
                token.0,
                TokenUser,
                null_mut(),
                0,
                &mut length,
            )
        };
        if length == 0 {
            return Err(io::Error::last_os_error());
        }
        // u64 elements give the TOKEN_USER structure the alignment it needs.
        let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
        // SAFETY: the buffer holds `length` bytes.
        if unsafe {
            windows_sys::Win32::Security::GetTokenInformation(
                token.0,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                length,
                &mut length,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a successful TokenUser query wrote a TOKEN_USER at the start.
        let sid = unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid };
        // SAFETY: `sid` points into `buffer`, which outlives these calls.
        let bytes = unsafe { sid_bytes(sid) }?;
        let mut string: *mut u16 = null_mut();
        // SAFETY: `sid` is valid; on success `string` is LocalAlloc'd.
        if unsafe { ConvertSidToStringSidW(sid, &mut string) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the string is NUL-terminated and freed exactly once.
        let text = unsafe {
            let mut len = 0;
            while *string.add(len) != 0 {
                len += 1;
            }
            let text = String::from_utf16_lossy(slice::from_raw_parts(string, len));
            LocalFree(string.cast());
            text
        };
        Ok(User { bytes, text })
    }

    /// A security descriptor that names the current user as owner and grants
    /// access to that user alone, without inheriting anything.
    struct Private(PSECURITY_DESCRIPTOR);
    impl Private {
        fn new(user: &User, inherit_to_children: bool) -> io::Result<Self> {
            let flags = if inherit_to_children { "OICI" } else { "" };
            let sddl = format!("O:{0}D:P(A;{flags};FA;;;{0})", user.text);
            let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
            let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
            // SAFETY: `wide` is NUL-terminated; on success `descriptor` is LocalAlloc'd.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(descriptor))
        }
        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }
    }
    impl Drop for Private {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptor..., freed once.
            unsafe { LocalFree(self.0) };
        }
    }

    fn wide(path: &Path) -> io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return Err(invalid());
        }
        wide.push(0);
        Ok(wide)
    }

    /// Opens `path` itself, never what a reparse point there points to. Only
    /// a file that this call creates gets the private descriptor. Every
    /// handle Hamn opens on these paths, here and nowhere else in this
    /// module's Windows code, allows FILE_SHARE_DELETE (in the CreateFileW
    /// call below), so Hamn's own open handles never make `replace` fail.
    pub fn open(
        path: &Path,
        access: u32,
        disposition: u32,
        create_for: Option<&User>,
    ) -> io::Result<File> {
        let wide = wide(path)?;
        let private = create_for
            .map(|user| Private::new(user, false))
            .transpose()?;
        let attributes = private.as_ref().map(Private::attributes);
        // SAFETY: `wide` is NUL-terminated and `attributes` outlives the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                attributes.as_ref().map_or(null(), |a| a as *const _),
                disposition,
                FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a valid handle that nothing else owns.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    fn information(file: &File) -> io::Result<BY_HANDLE_FILE_INFORMATION> {
        // SAFETY: all-zero is a valid BY_HANDLE_FILE_INFORMATION, and the handle is open.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { zeroed() };
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    }

    /// The volume and the number of the file or folder there, which two names of
    /// one share.
    pub fn identity(path: &Path) -> io::Result<(u64, u64)> {
        let info = information(&open(path, 0, OPEN_EXISTING, None)?)?;
        let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
        Ok((info.dwVolumeSerialNumber.into(), index))
    }

    pub fn has_name(file: &File) -> io::Result<bool> {
        Ok(information(file)?.nNumberOfLinks > 0)
    }

    pub fn owner(file: &File) -> io::Result<Vec<u8>> {
        let mut owner: PSID = null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: the handle is open with READ_CONTROL; the out pointers are valid.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                null_mut(),
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // SAFETY: `owner` points into `descriptor`, freed after the copy.
        let bytes = unsafe { sid_bytes(owner) };
        unsafe { LocalFree(descriptor) };
        bytes
    }

    /// The allow entries of the handle's DACL (deny, audit and label entries
    /// only narrow access, so they are skipped; a deny entry placed before an
    /// allow entry does not excuse it), or `None` for a NULL DACL. Fails
    /// closed on an allow entry whose layout it cannot read.
    fn allowed_grants(file: &File, user: &User) -> io::Result<Option<Vec<trust::Grant>>> {
        let mut dacl: *mut ACL = null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: the handle is open with READ_CONTROL; the out pointers are valid.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // SAFETY: `dacl` is null or points into `descriptor`, freed after the copy.
        let grants = unsafe { read_grants(dacl, user) };
        unsafe { LocalFree(descriptor) };
        grants
    }

    /// SAFETY: `dacl` is null or a valid ACL that stays valid for the call.
    unsafe fn read_grants(dacl: *mut ACL, user: &User) -> io::Result<Option<Vec<trust::Grant>>> {
        if dacl.is_null() {
            return Ok(None);
        }
        // SAFETY: all-zero is a valid ACL_SIZE_INFORMATION.
        let mut size: ACL_SIZE_INFORMATION = unsafe { zeroed() };
        // SAFETY: `dacl` is valid and the length matches `size`.
        if unsafe {
            GetAclInformation(
                dacl,
                (&raw mut size).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut grants = Vec::new();
        for index in 0..size.AceCount {
            let mut ace = null_mut();
            // SAFETY: `index` is below the ACE count.
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: GetAce returned a pointer to an ACE inside the DACL.
            match unsafe { (*ace.cast::<ACE_HEADER>()).AceType } {
                ACCESS_ALLOWED_ACE_TYPE | ACCESS_ALLOWED_CALLBACK_ACE_TYPE => {
                    let ace = ace.cast::<ACCESS_ALLOWED_ACE>();
                    // SAFETY: both types store the mask, then the SID in place.
                    let (mask, sid) = unsafe { ((*ace).Mask, (&raw mut (*ace).SidStart) as PSID) };
                    // SAFETY: the SID lies inside the ACE, which lies inside the DACL.
                    let sid = unsafe { sid_bytes(sid) }?;
                    grants.push((trust::classify(&sid, &user.bytes), mask));
                }
                ACCESS_ALLOWED_COMPOUND_ACE_TYPE
                | ACCESS_ALLOWED_OBJECT_ACE_TYPE
                | ACCESS_ALLOWED_CALLBACK_OBJECT_ACE_TYPE => return Err(invalid()),
                _ => {}
            }
        }
        Ok(Some(grants))
    }

    /// The handle must be a directory or file as asked, not a reparse point,
    /// and owned by `user`. A file must also have exactly one link and at most
    /// `max_len` bytes. A file's DACL may name only `user`, SYSTEM and
    /// Administrators; a directory's may give others no write access.
    fn verify(file: &File, user: &User, directory: bool, max_len: u64) -> io::Result<()> {
        let info = information(file)?;
        let len = (u64::from(info.nFileSizeHigh) << 32) | u64::from(info.nFileSizeLow);
        let kind = trust::plain_kind(info.dwFileAttributes, directory);
        let links = directory || trust::single_link(info.nNumberOfLinks);
        if !kind
            || !links
            || (!directory && len > max_len)
            || !trust::owner_is_user(&owner(file)?, &user.bytes)
        {
            return Err(invalid());
        }
        let grants = allowed_grants(file, user)?;
        let trusted = if directory {
            trust::directory_dacl_blocks_others(grants.as_deref())
        } else {
            trust::file_dacl_is_private(grants.as_deref())
        };
        if !trusted {
            return Err(invalid());
        }
        Ok(())
    }

    /// Creates the private directory unless it exists, then verifies it.
    pub fn private_directory(path: &Path, user: &User) -> io::Result<File> {
        let wide = wide(path)?;
        let private = Private::new(user, true)?;
        let attributes = private.attributes();
        // SAFETY: `wide` is NUL-terminated and `attributes` outlives the call.
        if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
                return Err(error);
            }
        }
        existing_directory(path, user)
    }

    /// Opens an existing directory and verifies it; `NotFound` stays `NotFound`.
    pub fn existing_directory(path: &Path, user: &User) -> io::Result<File> {
        let directory = open(
            path,
            FILE_READ_ATTRIBUTES | READ_CONTROL,
            OPEN_EXISTING,
            None,
        )?;
        verify(&directory, user, true, 0)?;
        Ok(directory)
    }

    /// Verifies a file this call just opened.
    pub fn verify_file(file: &File, user: &User, max_len: u64) -> io::Result<()> {
        verify(file, user, false, max_len)
    }

    /// Takes an exclusive lock on the first byte, or answers `false` at once
    /// when another handle has it: it belongs to this handle, not the process.
    pub fn lock(file: &File) -> io::Result<bool> {
        // SAFETY: all-zero OVERLAPPED means offset 0 and no event.
        let mut range: OVERLAPPED = unsafe { zeroed() };
        // SAFETY: the handle is open and `range` outlives the call.
        let locked = unsafe {
            LockFileEx(
                file.as_raw_handle(),
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                1,
                0,
                &mut range,
            )
        };
        if locked != 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
            return Ok(false);
        }
        Err(error)
    }

    /// Releases the lock at once. Closing the handle also releases it, but
    /// Windows may do that later, and a second writer must not wait for it.
    pub fn unlock(file: &File) {
        // SAFETY: as in `lock`.
        let mut range: OVERLAPPED = unsafe { zeroed() };
        unsafe { UnlockFileEx(file.as_raw_handle(), 0, 1, 0, &mut range) };
    }

    /// Renames the open temporary `file` (named `from`) over `to`, then syncs
    /// it. The rename uses POSIX semantics, so it succeeds while another
    /// handle (a concurrent `read`, which takes no lock) has `to` open with
    /// FILE_SHARE_DELETE; MoveFileExW fails then with ERROR_ACCESS_DENIED
    /// (observed on Windows CI). Where the system or file system lacks them,
    /// it falls back to MoveFileExW, which an open handle on `to` can block:
    /// that is reported as an error and the old file stays intact, since
    /// the rename is all-or-nothing.
    pub fn replace(file: File, from: &Path, to: &Path) -> io::Result<()> {
        match rename_posix(&file, to) {
            Ok(()) => file.sync_all(),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(code) if code == ERROR_INVALID_PARAMETER as i32
                        || code == ERROR_NOT_SUPPORTED as i32
                        || code == ERROR_INVALID_FUNCTION as i32
                ) =>
            {
                drop(file);
                move_file(from, to)
            }
            Err(error) => Err(error),
        }
    }

    /// Renames by handle with FILE_RENAME_FLAG_POSIX_SEMANTICS (the handle
    /// needs DELETE access).
    fn rename_posix(file: &File, to: &Path) -> io::Result<()> {
        let to = std::path::absolute(to)?;
        let name: Vec<u16> = to.as_os_str().encode_wide().collect();
        if name.contains(&0) {
            return Err(invalid());
        }
        let name_bytes = name.len() * 2;
        let size = size_of::<FILE_RENAME_INFO>() + name_bytes;
        // u64 elements give the structure its alignment; the zero fill is the
        // NUL after the name.
        let mut buffer = vec![0u64; size.div_ceil(8)];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: the buffer holds the header plus `name_bytes` of name.
        unsafe {
            (*info).Anonymous.Flags =
                FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS;
            (*info).RootDirectory = null_mut();
            (*info).FileNameLength = name_bytes as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                (&raw mut (*info).FileName).cast::<u16>(),
                name.len(),
            );
        }
        // SAFETY: the handle is open with DELETE and `buffer` holds `size` bytes.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileRenameInfoEx,
                info.cast(),
                size as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn move_file(from: &Path, to: &Path) -> io::Result<()> {
        let (from, to) = (wide(from)?, wide(to)?);
        // SAFETY: both strings are NUL-terminated.
        if unsafe {
            MoveFileExW(
                from.as_ptr(),
                to.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}
#[cfg(windows)]
impl Drop for Lock {
    fn drop(&mut self) {
        windows_files::unlock(&self.0);
    }
}
#[cfg(windows)]
pub fn try_lock(path: &Path) -> io::Result<Option<Lock>> {
    let parent = path.parent().ok_or_else(invalid)?;
    let user = windows_files::current_user()?;
    windows_files::private_directory(parent, &user)?;
    let file = windows_files::open(
        path,
        windows_files::READ | windows_files::WRITE,
        windows_files::OPEN_OR_CREATE,
        Some(&user),
    )?;
    windows_files::verify_file(&file, &user, 0)?;
    Ok(windows_files::lock(&file)?.then(|| Lock(file)))
}
#[cfg(windows)]
fn open(path: &Path, max_len: u64) -> io::Result<Option<File>> {
    let parent = path.parent().ok_or_else(invalid)?;
    let user = windows_files::current_user()?;
    match windows_files::existing_directory(parent, &user) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    loop {
        let file = match windows_files::open(path, windows_files::READ, windows_files::EXISTING, None) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        // As on Unix: `replace` or `remove` came in between, also while it was
        // looked at, which asks more than once.
        match windows_files::verify_file(&file, &user, max_len) {
            Err(_) if !windows_files::has_name(&file)? => {}
            verified => return verified.map(|()| Some(file)),
        }
    }
}
#[cfg(windows)]
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().ok_or_else(invalid)?;
    let user = windows_files::current_user()?;
    windows_files::private_directory(parent, &user)?;
    // CREATE_NEW fails rather than reuse a name that is there.
    let (temp, mut output) = temporary(path, |temp| {
        windows_files::open(
            temp,
            windows_files::WRITE_DELETE,
            windows_files::NEW,
            Some(&user),
        )
    })?;
    let result = (|| {
        output.write_all(bytes)?;
        output.sync_all()?;
        // The handle stays open for the rename by handle; the data is already on disk.
        windows_files::replace(output, &temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// Absent is success, also without a folder. Windows has no call that brings
/// the change of a folder to the disk, so a crash can bring the file back.
#[cfg(windows)]
pub fn remove(path: &Path) -> io::Result<()> {
    let user = windows_files::current_user()?;
    let removed = windows_files::existing_directory(path.parent().ok_or_else(invalid)?, &user)
        .and_then(|_folder| fs::remove_file(path));
    match removed {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::BufRead,
        process::{Command, Stdio},
    };

    /// A folder of one test, removed on success and on failure.
    struct Folder(PathBuf);
    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("hamn-private-{name}-{}", std::process::id()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn names(&self) -> Vec<String> {
            let entries = fs::read_dir(self.0.join("records")).unwrap();
            entries.map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect()
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_file_is_read_up_to_the_cap_and_replaced_as_a_whole() {
        let folder = Folder::new("read");
        let path = folder.0.join("records/one.json");
        assert_eq!(read(&path, 9).unwrap(), None, "not even its folder is there");
        for bytes in [&b"longest"[..], b"new", b""] {
            replace(&path, bytes).unwrap();
            assert_eq!(read(&path, bytes.len()).unwrap().as_deref(), Some(bytes));
        }
        assert_eq!(read(&path.with_file_name("two.json"), 9).unwrap(), None);
        replace(&path, b"1234").unwrap();
        assert_eq!(read(&path, 3).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(folder.names(), ["one.json"], "no temporary file is left");
    }

    /// `vm status` and `vm start` read records that a run replaces meanwhile.
    /// Between opening a file and looking at it, that may have lost its name.
    #[test]
    fn a_file_that_is_replaced_while_it_is_read_has_its_old_or_its_new_content() {
        let folder = Folder::new("race");
        let path = folder.0.join("records/one.json");
        replace(&path, b"0").unwrap();
        let over = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                #[cfg(unix)]
                let put = |bytes: &[u8]| {
                    // As `replace` does it, without the waits for the disk.
                    let temp = path.with_file_name("temp");
                    fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?.write_all(bytes)?;
                    fs::rename(&temp, &path)
                };
                #[cfg(windows)]
                let put = |bytes: &[u8]| replace(&path, bytes);
                while !over.load(std::sync::atomic::Ordering::Relaxed) {
                    for bytes in [&b"1"[..], b"2"] {
                        put(bytes).unwrap();
                    }
                }
            });
            let until = std::time::Instant::now() + std::time::Duration::from_millis(500);
            let mut refused = None;
            while refused.is_none() && std::time::Instant::now() < until {
                refused = read(&path, 1).map(|bytes| assert_eq!(bytes.map(|bytes| bytes.len()), Some(1))).err();
            }
            over.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(refused.is_none(), "{refused:?}");
        });
        fs::hard_link(&path, folder.0.join("another")).unwrap();
        assert_eq!(read(&path, 1).unwrap_err().kind(), io::ErrorKind::InvalidData, "a second name is still refused");
    }

    #[test]
    fn a_name_that_a_crash_left_is_passed_over_and_not_touched() {
        let folder = Folder::new("left");
        let path = folder.0.join("records/one.json");
        replace(&path, b"1").unwrap();
        // More than all tests of this process use up.
        let left: Vec<_> =
            (0..1000).map(|n| path.with_file_name(format!(".one-{}-{n}.tmp", std::process::id()))).collect();
        for name in &left {
            fs::write(name, "left").unwrap();
        }
        replace(&path, b"2").unwrap();
        assert_eq!(read(&path, 9).unwrap().unwrap(), b"2");
        assert!(left.iter().all(|name| fs::read(name).unwrap() == b"left"));
        assert_eq!(folder.names().len(), left.len() + 1);
    }

    #[test]
    fn an_absent_file_is_removed_already_and_a_folder_never() {
        let folder = Folder::new("remove");
        let path = folder.0.join("records/one.json");
        remove(&path).unwrap();
        replace(&path, b"1").unwrap();
        replace(&path.with_file_name("two.json"), b"2").unwrap();
        for _ in 0..2 {
            remove(&path).unwrap();
            assert_eq!(folder.names(), ["two.json"]);
        }
        fs::create_dir(&path).unwrap();
        remove(&path).unwrap_err();
        assert!(path.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn removing_a_link_keeps_its_target_and_a_shared_folder_is_refused() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let folder = Folder::new("remove-link");
        let (path, outside) = (folder.0.join("records/one.json"), folder.0.join("outside"));
        replace(&path, b"1").unwrap();
        fs::write(&outside, "kept").unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&outside, &path).unwrap();
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(remove(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(path.is_symlink());
        fs::set_permissions(path.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
        remove(&path).unwrap();
        assert!(!path.is_symlink());
        assert_eq!(fs::read(&outside).unwrap(), b"kept");
    }

    #[test]
    fn a_content_that_cannot_take_its_place_leaves_nothing() {
        let folder = Folder::new("place");
        let path = folder.0.join("records/one.json");
        fs::create_dir(folder.0.join("records")).unwrap();
        fs::create_dir(&path).unwrap();
        replace(&path, b"1").unwrap_err();
        assert_eq!(folder.names(), ["one.json"]);
        let deeper = folder.0.join("a/b/one.json");
        assert_eq!(replace(&deeper, b"1").unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(try_lock(&deeper).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(!folder.0.join("a").exists(), "only the last folder is created");
    }

    #[test]
    fn a_lock_excludes_the_same_process_and_a_lock_file_holds_nothing() {
        let folder = Folder::new("lock");
        let path = folder.0.join("records/a.lock");
        let lock = try_lock(&path).unwrap().unwrap();
        assert!(try_lock(&path).unwrap().is_none());
        let other = try_lock(&path.with_file_name("b.lock")).unwrap();
        assert!(other.is_some());
        drop(lock);
        assert!(try_lock(&path).unwrap().is_some());
        let record = path.with_file_name("one.json");
        replace(&record, b"1").unwrap();
        assert_eq!(try_lock(&record).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    /// The preferences test owner, mode and names of the files; here is what
    /// they cannot see, the kind of the refusal.
    #[cfg(unix)]
    #[test]
    fn a_link_or_a_folder_in_place_of_a_file_is_invalid() {
        let folder = Folder::new("kind");
        let path = folder.0.join("records/one.json");
        let outside = folder.0.join("outside");
        fs::write(&outside, "").unwrap();
        replace(&path, b"1").unwrap();
        fs::remove_file(&path).unwrap();
        for put in [&(|| std::os::unix::fs::symlink(&outside, &path)) as &dyn Fn() -> io::Result<()>, &|| fs::create_dir(&path)] {
            put().unwrap();
            assert_eq!(read(&path, 9).unwrap_err().kind(), io::ErrorKind::InvalidData);
            assert_eq!(try_lock(&path).unwrap_err().kind(), io::ErrorKind::InvalidData);
            let _ = fs::remove_file(&path);
        }
        assert_eq!(fs::read(&outside).unwrap(), b"");
    }

    #[test]
    #[ignore = "spawned by a_lock_excludes_another_process_until_that_ends"]
    fn lock_holder_fixture() {
        let _lock = try_lock(Path::new(&std::env::var_os("HAMN_PRIVATE_FILES_TEST_LOCK").unwrap())).unwrap().unwrap();
        println!("HELD");
        io::stdin().read_exact(&mut [0u8]).unwrap();
    }

    #[test]
    fn a_lock_excludes_another_process_until_that_ends() {
        let folder = Folder::new("process");
        let path = folder.0.join("records/a.lock");
        let mut holder = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "private_files::tests::lock_holder_fixture", "--ignored", "--nocapture"])
            .env("HAMN_PRIVATE_FILES_TEST_LOCK", &path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Ends with the holder too, which leaves on its own when its input does.
        let held = io::BufReader::new(holder.stdout.take().unwrap()).lines().any(|line| line.unwrap().contains("HELD"));
        let meanwhile = try_lock(&path).unwrap().is_none();
        // Killed, so that nothing of its own releases the lock.
        holder.kill().unwrap();
        holder.wait().unwrap();
        assert!(held && meanwhile);
        assert!(try_lock(&path).unwrap().is_some());
    }
}

#[cfg(test)]
mod trust_tests {
    use super::trust::*;
    // A SID in binary form: revision 1, one sub-authority, authority 5.
    const USER: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0];
    #[test]
    fn owner_must_equal_the_user_sid_byte_for_byte() {
        let mut other = USER;
        other[8] = 22;
        assert!(owner_is_user(&USER, &USER));
        assert!(!owner_is_user(&other, &USER));
        assert!(
            !owner_is_user(&USER[..8], &USER),
            "a prefix is not the same SID"
        );
        assert!(!owner_is_user(&[], &[]), "an empty SID is never trusted");
        assert!(!owner_is_user(&USER, &[]));
    }
    #[test]
    fn only_a_link_count_of_exactly_one_is_trusted() {
        assert!(!single_link(0));
        assert!(single_link(1));
        assert!(!single_link(2));
        assert!(!single_link(u32::MAX));
    }
    #[test]
    fn reparse_points_and_the_wrong_kind_are_never_plain() {
        const ARCHIVE: u32 = 0x20;
        assert!(plain_kind(ARCHIVE, false));
        assert!(!plain_kind(ARCHIVE, true));
        assert!(plain_kind(ATTRIBUTE_DIRECTORY, true));
        assert!(!plain_kind(ATTRIBUTE_DIRECTORY, false));
        for reparse in [
            ATTRIBUTE_REPARSE_POINT | ARCHIVE,
            ATTRIBUTE_REPARSE_POINT | ATTRIBUTE_DIRECTORY,
        ] {
            assert!(!plain_kind(reparse, false));
            assert!(!plain_kind(reparse, true));
        }
    }

    // Binary SIDs: revision, sub-authority count, 6-byte authority (5 = NT),
    // then little-endian sub-authorities.
    const SYSTEM_SID: [u8; 12] = [1, 1, 0, 0, 0, 0, 0, 5, 18, 0, 0, 0]; // S-1-5-18
    const ADMINISTRATORS_SID: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x20, 0x02, 0, 0]; // S-1-5-32-544
    const USERS_SID: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 0x21, 0x02, 0, 0]; // S-1-5-32-545
    const FULL_CONTROL: u32 = 0x001F_01FF;
    const READ_DATA: u32 = 0x1;
    const FILE_ADD_FILE: u32 = 0x2;
    const FILE_ADD_SUBDIRECTORY: u32 = 0x4;
    const FILE_DELETE_CHILD: u32 = 0x40;
    const DELETE: u32 = 0x1_0000;
    const WRITE_DAC: u32 = 0x4_0000;
    const WRITE_OWNER: u32 = 0x8_0000;
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const GENERIC_ALL: u32 = 0x1000_0000;
    const WRITE_FAMILY: [u32; 10] = [
        FILE_ADD_FILE,
        FILE_ADD_SUBDIRECTORY,
        0x10,  // FILE_WRITE_EA
        0x100, // FILE_WRITE_ATTRIBUTES
        FILE_DELETE_CHILD,
        DELETE,
        WRITE_DAC,
        WRITE_OWNER,
        GENERIC_WRITE,
        GENERIC_ALL,
    ];

    #[test]
    fn sids_are_classified_as_user_system_administrators_or_other() {
        assert_eq!(classify(&USER, &USER), Principal::User);
        assert_eq!(classify(&SYSTEM_SID, &USER), Principal::System);
        assert_eq!(
            classify(&ADMINISTRATORS_SID, &USER),
            Principal::Administrators
        );
        assert_eq!(classify(&USERS_SID, &USER), Principal::Other);
        assert_eq!(classify(&ADMINISTRATORS_SID[..12], &USER), Principal::Other);
        assert_eq!(classify(&[], &USER), Principal::Other);
        assert_eq!(
            classify(&[], &[]),
            Principal::Other,
            "an empty SID names nobody"
        );
        // A service running as SYSTEM is its own user; the user match wins.
        assert_eq!(classify(&SYSTEM_SID, &SYSTEM_SID), Principal::User);
    }

    #[test]
    fn dacl_rejects_other_principals_on_files() {
        use Principal::*;
        assert!(file_dacl_is_private(Some(&[(User, FULL_CONTROL)])));
        // Any allow ACE for another principal fails, even one that grants no
        // right the mode check would call dangerous (0o077 covers reads too).
        for mask in [0, READ_DATA, 0x80, 0x10_0000, FULL_CONTROL, 0x8000_0000] {
            assert!(
                !file_dacl_is_private(Some(&[(User, FULL_CONTROL), (Other, mask)])),
                "mask {mask:#x}"
            );
            assert!(
                !file_dacl_is_private(Some(&[(Other, mask), (User, FULL_CONTROL)])),
                "order must not matter, mask {mask:#x}"
            );
        }
    }

    #[test]
    fn dacl_allows_system_and_administrators() {
        use Principal::*;
        let grants = [
            (User, FULL_CONTROL),
            (System, FULL_CONTROL),
            (Administrators, FULL_CONTROL),
        ];
        assert!(file_dacl_is_private(Some(&grants)));
        assert!(directory_dacl_blocks_others(Some(&grants)));
        assert!(
            file_dacl_is_private(Some(&[])),
            "an empty DACL denies everyone"
        );
        assert!(directory_dacl_blocks_others(Some(&[])));
    }

    #[test]
    fn dacl_rejects_null_dacl() {
        // A NULL DACL grants everyone full access; it is not "no ACEs".
        assert!(!file_dacl_is_private(None));
        assert!(!directory_dacl_blocks_others(None));
    }

    #[test]
    fn directory_dacl_rejects_only_write_access_for_others() {
        use Principal::*;
        // Others may read and traverse (Unix 0o022 leaves read bits alone).
        for mask in [READ_DATA, 0x20, 0x1200A9, 0x8000_0000, 0x2000_0000] {
            assert!(
                directory_dacl_blocks_others(Some(&[(User, FULL_CONTROL), (Other, mask)])),
                "read-style mask {mask:#x}"
            );
        }
        for mask in WRITE_FAMILY {
            assert!(
                !directory_dacl_blocks_others(Some(&[(User, FULL_CONTROL), (Other, mask)])),
                "write-family mask {mask:#x}"
            );
            // The write bit hidden among read bits still counts.
            assert!(
                !directory_dacl_blocks_others(Some(&[(Other, READ_DATA | mask)])),
                "mixed mask {mask:#x}"
            );
            // The same right for the user, SYSTEM or Administrators is fine.
            for trusted in [User, System, Administrators] {
                assert!(directory_dacl_blocks_others(Some(&[(trusted, mask)])));
            }
        }
        assert_eq!(
            DIRECTORY_WRITE_MASK,
            WRITE_FAMILY.iter().fold(0, |all, bit| all | bit)
        );
    }
}
