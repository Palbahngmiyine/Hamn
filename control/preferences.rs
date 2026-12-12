use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(any(unix, windows))]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Workspace {
    Containers,
    Kubernetes,
}
impl Workspace {
    pub fn index(self) -> usize {
        if self == Self::Containers { 0 } else { 1 }
    }
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Preferences {
    version: u32,
    default_workspace: Workspace,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    recent_targets: Vec<Target>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    favorites: Vec<Target>,
}
/// Persist identifiers and configuration paths only, never CLI arguments,
/// endpoint credentials, tokens, or kubeconfig contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Target {
    Hamn {
        name: String,
    },
    Docker {
        name: String,
        config: Option<String>,
    },
    Kubernetes {
        name: String,
        namespace: Option<String>,
        config: Option<String>,
    },
}
impl Target {
    pub fn label(&self) -> String {
        match self {
            Self::Hamn { name } => format!("Hamn profile: {name}"),
            Self::Docker { name, config } => format!(
                "Docker context: {name} | config: {}",
                config.as_deref().unwrap_or("CLI default")
            ),
            Self::Kubernetes {
                name,
                namespace,
                config,
            } => format!(
                "Kubernetes: {name} / {} | kubeconfig: {}",
                namespace.as_deref().unwrap_or("context default"),
                config.as_deref().unwrap_or("CLI default")
            ),
        }
    }
    fn valid(&self) -> bool {
        let fields: Vec<&str> = match self {
            Self::Hamn { name } => vec![name],
            Self::Docker { name, config } => vec![name, config.as_deref().unwrap_or("")],
            Self::Kubernetes {
                name,
                namespace,
                config,
            } => vec![
                name,
                namespace.as_deref().unwrap_or(""),
                config.as_deref().unwrap_or(""),
            ],
        };
        !fields[0].is_empty()
            && fields
                .iter()
                .all(|s| s.len() <= 1024 && !s.chars().any(char::is_control))
    }
}
fn invalid() -> io::Error {
    io::Error::other("Invalid or unsafe ~/.hamn/tui.json; choose a default workspace to replace it")
}
pub fn path() -> io::Result<PathBuf> {
    path_from(cfg!(windows), |name| std::env::var_os(name))
}

fn path_from(windows: bool, var: impl Fn(&str) -> Option<std::ffi::OsString>) -> io::Result<PathBuf> {
    let home = crate::platform::config_home(windows, var).ok_or_else(invalid)?;
    Ok(PathBuf::from(home).join(".hamn/tui.json"))
}

#[cfg(test)]
mod platform {
    use super::*;

    #[test]
    fn windows_preferences_never_use_an_empty_home_as_the_current_directory() {
        for home in [None, Some(""), Some("preferred")] {
            for profile in [None, Some(""), Some("fallback")] {
                let path = path_from(true, |key| match key {
                    "HOME" => home.map(Into::into),
                    "USERPROFILE" => profile.map(Into::into),
                    _ => unreachable!(),
                });
                let expected = match (home, profile) {
                    (Some("preferred"), _) => Some("preferred"),
                    (_, Some("fallback")) => Some("fallback"),
                    _ => None,
                };
                assert_eq!(path.ok(), expected.map(|dir| Path::new(dir).join(".hamn/tui.json")));
            }
        }
    }
}
// Unix and Windows each check owner, link count and no-follow before touching
// the file (the Windows checks are in `windows_files`). Rather than read or
// write the file without them, every access fails on any other platform.
#[cfg(not(any(unix, windows)))]
fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "TUI preferences are not supported on {}: their safety checks need Unix or Windows file ownership",
            crate::platform::CURRENT.name()
        ),
    )
}
#[cfg(not(any(unix, windows)))]
fn update_lock(_: &Path) -> io::Result<UpdateLock> {
    Err(unsupported())
}
#[cfg(not(any(unix, windows)))]
fn load_document(_: &Path) -> io::Result<Option<Preferences>> {
    Err(unsupported())
}
#[cfg(not(any(unix, windows)))]
fn save_document(_: &Path, _: &Preferences) -> io::Result<()> {
    Err(unsupported())
}

/// Windows trust decisions that need no Windows API, so this Mac can test them.
/// A preferences file or its directory is trusted only if its owner is exactly
/// the current process token's user SID (an Administrators-group owner is not
/// accepted), the file has one link, and neither is a reparse point.
#[cfg(any(windows, test))]
mod trust {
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
/// All TUI writers use this stable, private inode; the JSON itself is renamed.
/// Contention is reported rather than blocking terminal input. Readers observe
/// an old or new complete document and need no lock. Never unlink the lock file.
struct UpdateLock {
    _file: fs::File,
}
#[cfg(unix)]
impl Drop for UpdateLock {
    fn drop(&mut self) {
        // Another thread may fork a PTY child while this descriptor is open.
        // CLOEXEC closes it at exec, but cannot release an inherited flock
        // before exec. End our critical section explicitly on the shared open
        // file description so an unrelated child cannot keep preferences busy.
        loop {
            if unsafe { libc::flock(self._file.as_raw_fd(), libc::LOCK_UN) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            assert_eq!(
                error.kind(),
                io::ErrorKind::Interrupted,
                "cannot unlock TUI preferences: {error}"
            );
        }
    }
}
#[cfg(unix)]
fn update_lock(path: &Path) -> io::Result<UpdateLock> {
    let parent = path.parent().ok_or_else(invalid)?;
    match fs::DirBuilder::new().mode(0o700).create(parent) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    directory(parent)?;
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(parent.join("tui.lock"))?;
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
        || metadata.len() != 0
    {
        return Err(invalid());
    }
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            break;
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if error.kind() == io::ErrorKind::WouldBlock {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "TUI preferences are busy in another instance; retry after it finishes",
            ));
        }
        return Err(error);
    }
    Ok(UpdateLock { _file: file })
}
#[cfg(unix)]
fn load_document(path: &Path) -> io::Result<Option<Preferences>> {
    let parent = path.parent().ok_or_else(invalid)?;
    match directory(parent) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    }
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)
    {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::geteuid() }
        || metadata.nlink() != 1
        || metadata.mode() & 0o077 != 0
        || metadata.len() > 65536
    {
        return Err(invalid());
    }
    parse_document(&mut file).map(Some)
}
/// Reads at most 64 KiB from a file whose owner and link count the caller has
/// already verified, and accepts only a version 1 document within the limits.
#[cfg(any(unix, windows))]
fn parse_document(file: &mut fs::File) -> io::Result<Preferences> {
    let mut bytes = Vec::new();
    Read::by_ref(file).take(65537).read_to_end(&mut bytes)?;
    if bytes.len() > 65536 {
        return Err(invalid());
    }
    let value: Preferences = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if value.version != 1
        || value.recent_targets.len() > 32
        || value.favorites.len() > 32
        || !value
            .recent_targets
            .iter()
            .chain(&value.favorites)
            .all(Target::valid)
    {
        return Err(invalid());
    }
    Ok(value)
}
#[cfg(unix)]
fn save_document(path: &Path, preferences: &Preferences) -> io::Result<()> {
    let parent = path.parent().ok_or_else(invalid)?;
    match fs::DirBuilder::new().mode(0o700).create(parent) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    directory(parent)?;
    // Opening the directory first keeps the durability check tied to this directory.
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(parent)?;
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp = parent.join(format!(
        ".tui-{}-{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        let bytes = serde_json::to_vec(preferences)?;
        output.write_all(&bytes)?;
        output.sync_all()?;
        fs::rename(&temp, path)?;
        dir.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

/// Windows file access for the preferences. Every handle is opened without
/// following a reparse point, then judged from the handle itself (attributes,
/// link count, owner SID, and the DACL: a file may name only the user, SYSTEM
/// and Administrators; a directory may give others no write access), so the
/// answer cannot change between check and use.
#[cfg(windows)]
mod windows_files {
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

    /// Takes an exclusive lock on the first byte or fails at once with
    /// `WouldBlock`. The lock belongs to this handle, not to the process.
    pub fn lock(file: &File) -> io::Result<()> {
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
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "TUI preferences are busy in another instance; retry after it finishes",
            ));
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
    /// handle (a concurrent `load`, which takes no lock) has `to` open with
    /// FILE_SHARE_DELETE; MoveFileExW fails then with ERROR_ACCESS_DENIED
    /// (observed on Windows CI). Where the system or file system lacks them,
    /// it falls back to MoveFileExW, which an open handle on `to` can block:
    /// that is reported as an error and the old document stays intact, since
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
impl Drop for UpdateLock {
    fn drop(&mut self) {
        windows_files::unlock(&self._file);
    }
}
#[cfg(windows)]
fn update_lock(path: &Path) -> io::Result<UpdateLock> {
    let parent = path.parent().ok_or_else(invalid)?;
    let user = windows_files::current_user()?;
    windows_files::private_directory(parent, &user)?;
    let file = windows_files::open(
        &parent.join("tui.lock"),
        windows_files::READ | windows_files::WRITE,
        windows_files::OPEN_OR_CREATE,
        Some(&user),
    )?;
    windows_files::verify_file(&file, &user, 0)?;
    windows_files::lock(&file)?;
    Ok(UpdateLock { _file: file })
}
#[cfg(windows)]
fn load_document(path: &Path) -> io::Result<Option<Preferences>> {
    let parent = path.parent().ok_or_else(invalid)?;
    let user = windows_files::current_user()?;
    match windows_files::existing_directory(parent, &user) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let mut file =
        match windows_files::open(path, windows_files::READ, windows_files::EXISTING, None) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
    windows_files::verify_file(&file, &user, 65536)?;
    parse_document(&mut file).map(Some)
}
#[cfg(windows)]
fn save_document(path: &Path, preferences: &Preferences) -> io::Result<()> {
    let parent = path.parent().ok_or_else(invalid)?;
    let user = windows_files::current_user()?;
    windows_files::private_directory(parent, &user)?;
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp = parent.join(format!(
        ".tui-{}-{}.tmp",
        std::process::id(),
        SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    // CREATE_NEW fails rather than reuse a name someone else planted.
    let mut output = windows_files::open(
        &temp,
        windows_files::WRITE_DELETE,
        windows_files::NEW,
        Some(&user),
    )?;
    let result = (|| {
        let bytes = serde_json::to_vec(preferences)?;
        output.write_all(&bytes)?;
        output.sync_all()?;
        // The handle stays open for the rename by handle; the data is already on disk.
        windows_files::replace(output, &temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub fn load(path: &Path) -> io::Result<Option<Workspace>> {
    Ok(load_document(path)?.map(|value| value.default_workspace))
}
pub fn save(path: &Path, workspace: Workspace) -> io::Result<()> {
    let _lock = update_lock(path)?;
    let mut value = load_document(path).ok().flatten().unwrap_or(Preferences {
        version: 1,
        default_workspace: workspace,
        recent_targets: Vec::new(),
        favorites: Vec::new(),
    });
    value.default_workspace = workspace;
    save_document(path, &value)
}
pub fn targets(path: &Path, favorites: bool) -> io::Result<Vec<Target>> {
    Ok(load_document(path)?.map_or(Vec::new(), |value| {
        if favorites {
            value.favorites
        } else {
            value.recent_targets
        }
    }))
}
pub fn remember_target(path: &Path, target: Target, favorite: bool) -> io::Result<()> {
    if !target.valid() {
        return Err(invalid());
    }
    let lock = update_lock(path)?;
    remember_target_locked(path, target, favorite, &lock)
}
fn remember_target_locked(
    path: &Path,
    target: Target,
    favorite: bool,
    _lock: &UpdateLock,
) -> io::Result<()> {
    let mut value = load_document(path)?.ok_or_else(invalid)?;
    let values = if favorite {
        &mut value.favorites
    } else {
        &mut value.recent_targets
    };
    let existing = values.iter().position(|saved| saved == &target);
    if let Some(index) = existing {
        values.remove(index);
    }
    if !favorite || existing.is_none() {
        values.insert(0, target);
    }
    values.truncate(32);
    let bytes = serde_json::to_vec(&value)?;
    if bytes.len() > 65536 {
        return Err(invalid());
    }
    save_document(path, &value)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};
    #[test]
    fn forked_child_cannot_extend_a_completed_preference_update_lock() {
        let root =
            std::env::temp_dir().join(format!("hamn-preference-fork-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join(".hamn/tui.json");
        save(&path, Workspace::Containers).unwrap();
        let lock = update_lock(&path).unwrap();
        let mut pipe = [0; 2];
        assert_eq!(unsafe { libc::pipe(pipe.as_mut_ptr()) }, 0);
        for fd in pipe {
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let child = unsafe { libc::fork() };
        assert!(child >= 0);
        if child == 0 {
            // The multithreaded test runner's child uses only async-signal-safe
            // libc operations before _exit; it never enters Rust allocation.
            unsafe {
                libc::close(pipe[1]);
                let mut poll = libc::pollfd {
                    fd: pipe[0],
                    events: libc::POLLIN,
                    revents: 0,
                };
                let ready = libc::poll(&mut poll, 1, 5000);
                libc::_exit(if ready > 0 { 0 } else { 1 });
            }
        }
        unsafe {
            libc::close(pipe[0]);
        }
        drop(lock);
        let result = save(&path, Workspace::Kubernetes);
        unsafe {
            libc::close(pipe[1]);
        }
        let mut status = 0;
        assert_eq!(unsafe { libc::waitpid(child, &mut status, 0) }, child);
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
        result.unwrap();
        assert_eq!(load(&path).unwrap(), Some(Workspace::Kubernetes));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn target_labels_distinguish_same_context_in_different_configuration_files() {
        let first = Target::Docker {
            name: "dev".into(),
            config: Some("/first/config".into()),
        };
        let second = Target::Docker {
            name: "dev".into(),
            config: Some("/second/config".into()),
        };
        assert_ne!(first.label(), second.label());
        let first = Target::Kubernetes {
            name: "dev".into(),
            namespace: None,
            config: Some("/first/kubeconfig".into()),
        };
        let second = Target::Kubernetes {
            name: "dev".into(),
            namespace: None,
            config: Some("/second/kubeconfig".into()),
        };
        assert_ne!(first.label(), second.label());
        assert!(first.label().contains("/first/kubeconfig"));
    }
    #[test]
    fn preference_lock_rejects_links_unsafe_permissions_and_non_files() {
        let root =
            std::env::temp_dir().join(format!("hamn-preference-lock-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join(".hamn/tui.json");
        save(&path, Workspace::Containers).unwrap();
        let lock = root.join(".hamn/tui.lock");
        assert_eq!(fs::metadata(&lock).unwrap().mode() & 0o777, 0o600);
        let before = fs::read(&path).unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(save(&path, Workspace::Kubernetes).is_err());
        fs::remove_file(&lock).unwrap();
        let external = root.join("outside");
        fs::write(&external, "keep").unwrap();
        symlink(&external, &lock).unwrap();
        assert!(save(&path, Workspace::Kubernetes).is_err());
        assert_eq!(fs::read_to_string(&external).unwrap(), "keep");
        fs::remove_file(&lock).unwrap();
        fs::create_dir(&lock).unwrap();
        assert!(save(&path, Workspace::Kubernetes).is_err());
        fs::remove_dir(&lock).unwrap();
        fs::write(&lock, "").unwrap();
        fs::set_permissions(&lock, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&lock, root.join("hardlink")).unwrap();
        assert!(save(&path, Workspace::Kubernetes).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    #[ignore = "spawned by concurrent_target_writers_preserve_changes_after_contention"]
    fn target_writer_fixture() {
        let path = PathBuf::from(std::env::var_os("HAMN_PREFERENCES_TEST_PATH").unwrap());
        let first = std::env::var("HAMN_PREFERENCES_TEST_WRITER").unwrap() == "first";
        if first {
            let lock = update_lock(&path).unwrap();
            println!("WRITER_LOCKED");
            io::stdout().flush().unwrap();
            io::stdin().read_exact(&mut [0u8]).unwrap();
            remember_target_locked(
                &path,
                Target::Hamn {
                    name: "first".into(),
                },
                false,
                &lock,
            )
            .unwrap();
        } else {
            let target = Target::Hamn {
                name: "second".into(),
            };
            assert_eq!(
                remember_target(&path, target.clone(), true)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::WouldBlock
            );
            println!("WRITER_BUSY");
            io::stdout().flush().unwrap();
            io::stdin().read_exact(&mut [0u8]).unwrap();
            remember_target(&path, target, true).unwrap();
        }
        println!("WRITER_COMMITTED");
        io::stdout().flush().unwrap();
    }
    #[test]
    fn concurrent_target_writers_preserve_changes_after_contention() {
        struct Writer {
            child: std::process::Child,
            lines: std::sync::mpsc::Receiver<String>,
        }
        impl Drop for Writer {
            fn drop(&mut self) {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
        impl Writer {
            fn start(path: &Path, which: &str) -> Self {
                use std::io::BufRead;
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "preferences::tests::target_writer_fixture",
                        "--ignored",
                        "--nocapture",
                    ])
                    .env("HAMN_PREFERENCES_TEST_PATH", path)
                    .env("HAMN_PREFERENCES_TEST_WRITER", which)
                    .stdin(std::process::Stdio::piped())
                    .stdout(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                let stdout = child.stdout.take().unwrap();
                let (send, lines) = std::sync::mpsc::channel();
                std::thread::spawn(move || {
                    for line in io::BufReader::new(stdout).lines() {
                        if send.send(line.unwrap()).is_err() {
                            break;
                        }
                    }
                });
                Self { child, lines }
            }
            fn until(&self, marker: &str) {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                loop {
                    let line = self
                        .lines
                        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                        .unwrap();
                    if line.contains(marker) {
                        return;
                    }
                }
            }
            fn release(&mut self) {
                self.child.stdin.as_mut().unwrap().write_all(b"1").unwrap();
            }
        }
        let root = std::env::temp_dir().join(format!(
            "hamn-concurrent-preferences-{}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        let path = root.join(".hamn/tui.json");
        save(&path, Workspace::Containers).unwrap();
        let mut first = Writer::start(&path, "first");
        first.until("WRITER_LOCKED");
        let mut second = Writer::start(&path, "second");
        second.until("WRITER_BUSY");
        assert!(targets(&path, false).unwrap().is_empty());
        assert!(targets(&path, true).unwrap().is_empty());
        first.release();
        first.until("WRITER_COMMITTED");
        assert!(first.child.wait().unwrap().success());
        second.release();
        second.until("WRITER_COMMITTED");
        assert!(second.child.wait().unwrap().success());
        assert_eq!(
            targets(&path, false).unwrap(),
            vec![Target::Hamn {
                name: "first".into()
            }]
        );
        assert_eq!(
            targets(&path, true).unwrap(),
            vec![Target::Hamn {
                name: "second".into()
            }]
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn targets_are_bounded_atomic_private_and_preserved_by_workspace_changes() {
        let root =
            std::env::temp_dir().join(format!("hamn-target-preferences-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join(".hamn/tui.json");
        save(&path, Workspace::Containers).unwrap();
        let target = Target::Kubernetes {
            name: "dev".into(),
            namespace: Some("work".into()),
            config: Some("/fixture/config".into()),
        };
        remember_target(&path, target.clone(), false).unwrap();
        remember_target(&path, target.clone(), true).unwrap();
        save(&path, Workspace::Kubernetes).unwrap();
        assert_eq!(targets(&path, true).unwrap(), vec![target.clone()]);
        assert_eq!(targets(&path, false).unwrap(), vec![target.clone()]);
        remember_target(&path, target, true).unwrap();
        assert!(targets(&path, true).unwrap().is_empty());
        for i in 0..40 {
            remember_target(
                &path,
                Target::Hamn {
                    name: format!("profile-{i}"),
                },
                false,
            )
            .unwrap();
        }
        assert_eq!(targets(&path, false).unwrap().len(), 32);
        let before = fs::read(&path).unwrap();
        assert!(
            remember_target(
                &path,
                Target::Hamn {
                    name: "bad\nname".into()
                },
                false
            )
            .is_err()
        );
        assert_eq!(fs::read(&path).unwrap(), before);
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert!(
            serde_json::from_str::<Target>(r#"{"kind":"hamn","name":"dev","token":"secret"}"#)
                .is_err()
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn preferences_roundtrip_reject_corruption_and_never_follow_links() {
        let root = std::env::temp_dir().join(format!("hamn-preferences-{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let path = root.join(".hamn/tui.json");
        assert_eq!(load(&path).unwrap(), None);
        for workspace in [Workspace::Containers, Workspace::Kubernetes] {
            save(&path, workspace).unwrap();
            assert_eq!(load(&path).unwrap(), Some(workspace));
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        }
        for text in [
            "",
            "{}",
            "null",
            "{\"version\":2,\"defaultWorkspace\":\"containers\"}",
            "{\"version\":1,\"defaultWorkspace\":\"vm\"}",
            "bad",
            "{\"version\":1,\"version\":1}",
        ] {
            fs::write(&path, text).unwrap();
            assert!(load(&path).is_err());
        }
        save(&path, Workspace::Containers).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load(&path).is_err());
        let outside = root.join("outside");
        fs::write(&outside, "preserved").unwrap();
        fs::remove_file(&path).unwrap();
        symlink(&outside, &path).unwrap();
        assert!(load(&path).is_err());
        save(&path, Workspace::Kubernetes).unwrap();
        assert_eq!(fs::read_to_string(outside).unwrap(), "preserved");
        fs::remove_dir_all(root).unwrap();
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

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::windows::{
        fs::{OpenOptionsExt, symlink_file},
        io::AsRawHandle,
    };
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
            Authorization::{
                ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT, SetSecurityInfo,
            },
            DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetLengthSid,
            GetSecurityDescriptorDacl, OWNER_SECURITY_INFORMATION,
            PROTECTED_DACL_SECURITY_INFORMATION, PSID,
        },
    };

    /// ACE_HEADER.AceType of an ACCESS_ALLOWED_ACE (winnt.h).
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;

    /// A throwaway home directory that is removed on success and on failure.
    struct Home(PathBuf);
    impl Home {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir()
                .join(format!("hamn-preferences-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir(&root).unwrap();
            Self(root)
        }
        fn path(&self) -> PathBuf {
            self.0.join(".hamn").join("tui.json")
        }
    }
    impl Drop for Home {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fn is_invalid<T>(result: io::Result<T>) -> bool {
        matches!(result, Err(e) if e.to_string().contains("Invalid or unsafe"))
    }
    /// The SIDs of every ACCESS_ALLOWED ACE in the file's DACL.
    fn allowed_sids(path: &Path) -> Vec<Vec<u8>> {
        let file = fs::File::open(path).unwrap();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: the handle is open for reading; the out pointers are valid.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(status, 0);
        assert!(!dacl.is_null(), "a NULL DACL grants access to everyone");
        // SAFETY: all-zero is a valid ACL_SIZE_INFORMATION.
        let mut size: ACL_SIZE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: `dacl` is a valid ACL and the length matches `size`.
        assert_ne!(
            unsafe {
                GetAclInformation(
                    dacl,
                    (&raw mut size).cast(),
                    size_of::<ACL_SIZE_INFORMATION>() as u32,
                    AclSizeInformation,
                )
            },
            0
        );
        let mut sids = Vec::new();
        for index in 0..size.AceCount {
            let mut ace = std::ptr::null_mut();
            // SAFETY: `index` is below the ACE count.
            assert_ne!(unsafe { GetAce(dacl, index, &mut ace) }, 0);
            // SAFETY: GetAce returned a pointer to an ACE inside the DACL.
            unsafe {
                if (*ace.cast::<ACE_HEADER>()).AceType == ACCESS_ALLOWED_ACE_TYPE {
                    let sid = (&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart) as PSID;
                    sids.push(
                        std::slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize)
                            .to_vec(),
                    );
                }
            }
        }
        // SAFETY: `descriptor` came from GetSecurityInfo and nothing uses it now.
        unsafe { LocalFree(descriptor) };
        sids
    }
    /// Replaces the DACL of `path` (a file or directory) with the one `sddl`
    /// describes, protected so nothing is inherited.
    fn set_dacl(path: &Path, sddl: &str) {
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        let file = fs::OpenOptions::new()
            .read(true)
            .access_mode(0x0004_0000 | 0x0002_0000) // WRITE_DAC | READ_CONTROL
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .unwrap();
        let wide: Vec<u16> = sddl.encode_utf16().chain([0]).collect();
        let mut descriptor = std::ptr::null_mut();
        // SAFETY: `wide` is NUL-terminated and `descriptor` is a valid out pointer.
        assert_ne!(
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    std::ptr::null_mut(),
                )
            },
            0,
            "{sddl}"
        );
        let (mut present, mut defaulted) = (0, 0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: `descriptor` is valid and the out pointers are valid.
        assert_ne!(
            unsafe {
                GetSecurityDescriptorDacl(descriptor, &mut present, &mut dacl, &mut defaulted)
            },
            0
        );
        assert!(present != 0, "{sddl} has no DACL section"); // a null `dacl` is a NULL DACL
        // SAFETY: the handle has WRITE_DAC; `dacl` lives inside `descriptor`.
        let status = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            )
        };
        // SAFETY: allocated by ConvertStringSecurityDescriptor..., freed once.
        unsafe { LocalFree(descriptor) };
        assert_eq!(status, 0, "SetSecurityInfo failed for {sddl}");
    }
    fn junction(link: &Path, target: &Path) {
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .unwrap();
        assert!(output.status.success(), "mklink /J failed: {output:?}");
    }

    #[test]
    fn windows_preferences_round_trip() {
        let home = Home::new("round-trip");
        let path = home.path();
        assert_eq!(
            load(&path).unwrap(),
            None,
            "a missing directory is not an error"
        );
        save(&path, Workspace::Containers).unwrap();
        assert_eq!(load(&path).unwrap(), Some(Workspace::Containers));
        save(&path, Workspace::Kubernetes).unwrap();
        assert_eq!(load(&path).unwrap(), Some(Workspace::Kubernetes));
        let target = Target::Docker {
            name: "dev".into(),
            config: Some(r"C:\Users\someone\.docker".into()),
        };
        remember_target(&path, target.clone(), false).unwrap();
        assert_eq!(targets(&path, false).unwrap(), vec![target]);
        let leftovers = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter(|entry| {
                let entry = entry.as_ref().unwrap();
                entry.file_name().to_string_lossy().starts_with(".tui-")
            })
            .count();
        assert_eq!(leftovers, 0, "temporary files are removed");
    }

    #[test]
    fn windows_preferences_reject_hard_linked_file() {
        let home = Home::new("hard-link");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        fs::hard_link(&path, home.0.join("alias.json")).unwrap();
        assert!(is_invalid(load(&path)));
        assert!(is_invalid(targets(&path, false)));
    }

    #[test]
    fn windows_preferences_reject_reparse_point() {
        // A directory junction needs no privilege, so the parent case always runs.
        let home = Home::new("reparse-parent");
        let real = home.0.join("real");
        let real_path = real.join("tui.json");
        save(&real_path, Workspace::Containers).unwrap();
        junction(&home.0.join(".hamn"), &real);
        let path = home.path();
        assert!(is_invalid(load(&path)));
        assert!(is_invalid(save(&path, Workspace::Kubernetes)));
        assert_eq!(load(&real_path).unwrap(), Some(Workspace::Containers));

        // A file symbolic link needs a privilege the runner may lack.
        let home = Home::new("reparse-file");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        let outside = home.0.join("outside.json");
        fs::write(&outside, "preserved").unwrap();
        fs::remove_file(&path).unwrap();
        if let Err(error) = symlink_file(&outside, &path) {
            eprintln!("symbolic link not created ({error}); the junction case above ran");
            return;
        }
        assert!(is_invalid(load(&path)));
        save(&path, Workspace::Kubernetes).unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "preserved");
        assert!(
            !fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(load(&path).unwrap(), Some(Workspace::Kubernetes));
    }

    #[test]
    fn windows_preferences_do_not_create_through_a_dangling_junction() {
        // `.hamn` is a junction to a directory that does not exist yet; saving
        // must refuse it rather than create the target through the junction.
        let home = Home::new("dangling-junction");
        let real = home.0.join("real");
        junction(&home.0.join(".hamn"), &real);
        let path = home.path();
        assert!(is_invalid(save(&path, Workspace::Containers)));
        assert_eq!(
            fs::symlink_metadata(&real)
                .map_err(|error| error.kind())
                .err(),
            Some(io::ErrorKind::NotFound),
            "the junction target must not exist"
        );
    }

    #[test]
    fn windows_preferences_new_file_is_private() {
        let home = Home::new("private");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        let user = windows_files::current_user().unwrap();
        for file in [path.clone(), path.with_file_name("tui.lock")] {
            let sids = allowed_sids(&file);
            assert!(!sids.is_empty(), "{file:?} has no allow ACE at all");
            assert!(
                sids.iter().all(|sid| *sid == user.bytes),
                "{file:?}: {sids:?}"
            );
            let handle = fs::File::open(&file).unwrap();
            assert_eq!(windows_files::owner(&handle).unwrap(), user.bytes);
        }
    }

    #[test]
    fn windows_preferences_reject_foreign_owner() {
        let home = Home::new("owner");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        // BUILTIN\Administrators: a group an elevated user may name as owner.
        let name: Vec<u16> = "S-1-5-32-544".encode_utf16().chain([0]).collect();
        let mut sid: PSID = std::ptr::null_mut();
        // SAFETY: `name` is NUL-terminated and `sid` is a valid out pointer.
        assert_ne!(
            unsafe { ConvertStringSidToSidW(name.as_ptr(), &mut sid) },
            0
        );
        let file = fs::OpenOptions::new()
            .read(true)
            .access_mode(0x0008_0000 | 0x0002_0000) // WRITE_OWNER | READ_CONTROL
            .open(&path)
            .unwrap();
        // SAFETY: the handle has WRITE_OWNER and `sid` is valid.
        let status = unsafe {
            SetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                sid,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        drop(file);
        // SAFETY: allocated by ConvertStringSidToSidW, freed once.
        unsafe { LocalFree(sid) };
        if status != 0 {
            eprintln!(
                "owner not changed (error {status}); the pure owner test covers the decision"
            );
            return;
        }
        assert!(is_invalid(load(&path)));
        assert!(is_invalid(targets(&path, false)));
    }

    #[test]
    fn windows_preferences_reject_file_shared_with_everyone() {
        let home = Home::new("everyone-file");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        let user = windows_files::current_user().unwrap().text;
        // Positive control: SYSTEM and Administrators beside the user are fine.
        set_dacl(
            &path,
            &format!("D:P(A;;FA;;;{user})(A;;FA;;;SY)(A;;FA;;;BA)"),
        );
        assert_eq!(load(&path).unwrap(), Some(Workspace::Containers));
        // Everyone (WD) may only read, which is still more than the Unix 0o077 allows.
        set_dacl(&path, &format!("D:P(A;;FA;;;{user})(A;;FR;;;WD)"));
        assert!(is_invalid(load(&path)));
        assert!(is_invalid(targets(&path, false)));
        // Saving replaces the document with a fresh private one (as on Unix, the
        // old file is never read), which makes it trusted again.
        save(&path, Workspace::Kubernetes).unwrap();
        assert_eq!(load(&path).unwrap(), Some(Workspace::Kubernetes));
    }

    #[test]
    fn windows_preferences_reject_lock_shared_with_everyone() {
        let home = Home::new("everyone-lock");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        let user = windows_files::current_user().unwrap().text;
        set_dacl(
            &path.with_file_name("tui.lock"),
            &format!("D:P(A;;FA;;;{user})(A;;FR;;;WD)"),
        );
        assert!(is_invalid(update_lock(&path)));
        assert!(is_invalid(save(&path, Workspace::Kubernetes)));
        assert_eq!(load(&path).unwrap(), Some(Workspace::Containers));
    }

    #[test]
    fn windows_preferences_directory_may_be_read_but_not_written_by_others() {
        let home = Home::new("everyone-directory");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        let directory = path.parent().unwrap();
        let user = windows_files::current_user().unwrap().text;
        // Everyone may read and traverse: allowed, as Unix allows 0o755.
        set_dacl(
            directory,
            &format!("D:P(A;OICI;FA;;;{user})(A;OICI;FR;;;WD)"),
        );
        assert_eq!(load(&path).unwrap(), Some(Workspace::Containers));
        save(&path, Workspace::Kubernetes).unwrap();
        // Creating children and changing directory metadata are both writes.
        for mask in ["0x2", "0x10", "0x100"] {
            set_dacl(directory, &format!("D:P(A;OICI;FA;;;{user})(A;;{mask};;;WD)"));
            assert!(is_invalid(load(&path)), "{mask}");
            assert!(is_invalid(save(&path, Workspace::Containers)), "{mask}");
            assert!(is_invalid(update_lock(&path)), "{mask}");
        }
        set_dacl(directory, &format!("D:P(A;OICI;FA;;;{user})"));
        assert_eq!(load(&path).unwrap(), Some(Workspace::Kubernetes));
    }

    #[test]
    fn windows_preferences_reject_null_dacl() {
        let home = Home::new("null-dacl");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        // SDDL "D:NO_ACCESS_CONTROL" is a NULL DACL: everyone has full access.
        set_dacl(&path, "D:NO_ACCESS_CONTROL");
        assert!(is_invalid(load(&path)));
    }

    #[test]
    fn windows_well_known_sid_literals_match_the_system() {
        for (text, literal) in [
            ("S-1-5-18", &trust::SYSTEM_SID[..]),
            ("S-1-5-32-544", &trust::ADMINISTRATORS_SID[..]),
        ] {
            let name: Vec<u16> = text.encode_utf16().chain([0]).collect();
            let mut sid: PSID = std::ptr::null_mut();
            // SAFETY: `name` is NUL-terminated and `sid` is a valid out pointer.
            assert_ne!(
                unsafe { ConvertStringSidToSidW(name.as_ptr(), &mut sid) },
                0
            );
            // SAFETY: a valid SID has GetLengthSid readable bytes.
            let bytes =
                unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), GetLengthSid(sid) as usize) }
                    .to_vec();
            // SAFETY: allocated by ConvertStringSidToSidW, freed once.
            unsafe { LocalFree(sid) };
            assert_eq!(bytes, literal, "{text}");
        }
    }

    #[test]
    fn windows_preferences_deny_entry_does_not_excuse_an_allow_entry() {
        let home = Home::new("deny-then-allow");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        let user = windows_files::current_user().unwrap().text;
        // A deny ACE before the allow ACE would block Everyone's write, but
        // the allow entry still names an other principal: refused.
        set_dacl(
            &path,
            &format!("D:P(D;;FW;;;WD)(A;;FA;;;{user})(A;;FR;;;WD)"),
        );
        assert!(is_invalid(load(&path)));
    }

    #[test]
    fn windows_preferences_conditional_allow_entry_for_others_is_refused() {
        let home = Home::new("callback-ace");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        let user = windows_files::current_user().unwrap().text;
        // An XA entry is an ACCESS_ALLOWED_CALLBACK ACE: its condition can
        // only narrow the grant, so it counts like a plain allow entry.
        set_dacl(
            &path,
            &format!("D:P(A;;FA;;;{user})(XA;;FR;;;WD;(Member_of {{SID(WD)}}))"),
        );
        assert!(is_invalid(load(&path)));
    }

    #[test]
    fn windows_preferences_save_replaces_a_document_hamn_holds_open() {
        let home = Home::new("open-reader");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        // A reader (as `load` is, without the update lock) keeps tui.json
        // open; all Hamn handles share DELETE, so a concurrent save works.
        let reader =
            windows_files::open(&path, windows_files::READ, windows_files::EXISTING, None).unwrap();
        save(&path, Workspace::Kubernetes).unwrap();
        drop(reader);
        assert_eq!(load(&path).unwrap(), Some(Workspace::Kubernetes));
    }

    #[test]
    fn windows_preferences_save_is_all_or_nothing_when_a_foreign_handle_holds_the_document() {
        let home = Home::new("foreign-holder");
        let path = home.path();
        save(&path, Workspace::Containers).unwrap();
        // Another program holds the document open without sharing DELETE
        // (share mode FILE_SHARE_READ | FILE_SHARE_WRITE). Whether Windows
        // lets the rename through is its decision; Hamn must report an error
        // and keep the old document, or replace it whole. The outcome is
        // printed so the CI log records which one happened.
        let holder = fs::OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&path)
            .unwrap();
        let saved = save(&path, Workspace::Kubernetes);
        eprintln!("save with a foreign handle open: {saved:?}");
        let expected = if saved.is_ok() {
            Workspace::Kubernetes
        } else {
            Workspace::Containers
        };
        assert_eq!(load(&path).unwrap(), Some(expected));
        let leftovers = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".tui-")
            })
            .count();
        assert_eq!(leftovers, 0, "the temporary file is removed");
        drop(holder);
        save(&path, Workspace::Kubernetes).unwrap();
        assert_eq!(load(&path).unwrap(), Some(Workspace::Kubernetes));
    }

    #[test]
    fn windows_preferences_lock_excludes_a_second_writer() {
        let home = Home::new("lock");
        let path = home.path();
        let first = update_lock(&path).unwrap();
        let second = update_lock(&path).err().expect("a second lock must fail");
        assert_eq!(second.kind(), io::ErrorKind::WouldBlock);
        let blocked = save(&path, Workspace::Containers).unwrap_err();
        assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
        assert!(!path.exists(), "a writer that lost the lock wrote nothing");
        drop(first);
        save(&path, Workspace::Containers).unwrap();
        assert_eq!(load(&path).unwrap(), Some(Workspace::Containers));
    }
}
