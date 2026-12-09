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
    // A Windows console often sets only USERPROFILE.
    let home = std::env::var_os("HOME").or_else(|| {
        cfg!(not(unix))
            .then(|| std::env::var_os("USERPROFILE"))
            .flatten()
    });
    Ok(PathBuf::from(home.ok_or_else(invalid)?).join(".hamn/tui.json"))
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
/// link count, owner SID), so the answer cannot change between check and use.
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
            CloseHandle, ERROR_ALREADY_EXISTS, ERROR_LOCK_VIOLATION, GENERIC_READ, GENERIC_WRITE,
            HANDLE, INVALID_HANDLE_VALUE, LocalFree,
        },
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
            },
            GetLengthSid, IsValidSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
            SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW,
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, GetFileInformationByHandle,
            LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
            MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW, OPEN_ALWAYS,
            OPEN_EXISTING, READ_CONTROL, UnlockFileEx,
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
    };

    pub const READ: u32 = GENERIC_READ;
    pub const WRITE: u32 = GENERIC_WRITE;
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
    /// a file that this call creates gets the private descriptor.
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

    /// The handle must be a directory or file as asked, not a reparse point,
    /// and owned by `user`. A file must also have exactly one link and at most
    /// `max_len` bytes.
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

    /// Replaces `to` with `from` and returns after the data reached the disk.
    pub fn replace(from: &Path, to: &Path) -> io::Result<()> {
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
    let mut output =
        windows_files::open(&temp, windows_files::WRITE, windows_files::NEW, Some(&user))?;
    let result = (|| {
        let bytes = serde_json::to_vec(preferences)?;
        output.write_all(&bytes)?;
        output.sync_all()?;
        // Rename needs the file closed; the data is already on disk.
        drop(output);
        windows_files::replace(&temp, path)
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
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;
    use std::os::windows::{
        fs::{OpenOptionsExt, symlink_file},
        io::AsRawHandle,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        Authorization::{ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT, SetSecurityInfo},
        DACL_SECURITY_INFORMATION, GetAce, GetAclInformation, GetLengthSid,
        OWNER_SECURITY_INFORMATION, PSID,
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
        sids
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
