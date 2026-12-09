//! Explicit Docker contexts use the Docker CLI's authenticated raw transport.
//! A private per-request Engine endpoint keeps the existing Engine API/JSON
//! contract intact for TLS and SSH contexts: a Unix socket in a new 0700
//! directory, or on Windows a named pipe `\\.\pipe\hamn-docker-<pid>-<128-bit
//! hex>` whose DACL allows only the current user, created as the first
//! instance of its name and rejecting remote clients. Every bridge is polled in
//! this future (no detached tasks); completion, timeout or cancellation drops
//! its owned CLI process groups (Windows: Job Objects) and closes or removes
//! only the endpoint we created.
//!
//! A CLI that exits unsuccessfully fails the request with its exit status and
//! stderr, for example an unknown context. The code is `outcomeUnknown` only
//! for a mutation whose transport had already relayed Engine response bytes;
//! before that, version negotiation cannot have finished and nothing was sent.
//!
//! Without Unix sockets or named pipes, `execute` fails with
//! `unsupportedOnPlatform` before starting any CLI process.
use crate::model::{Failure, Request, Result};
#[cfg(any(unix, windows))]
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
};
#[cfg(any(unix, windows))]
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::Command,
};

#[cfg(not(any(unix, windows)))]
pub async fn execute(
    _request: &Request,
    _events: Option<&crate::stream::Events>,
) -> Result<serde_json::Value> {
    Err(Failure::new(
        "unsupportedOnPlatform",
        format!(
            "explicit Docker contexts are not supported on {}: the bridge needs a Unix socket or a named pipe",
            crate::platform::CURRENT.name()
        ),
    ))
}

/// How many Engine connections one request relays at once.
#[cfg(any(unix, windows))]
const MAX_CONNECTIONS: usize = 16;

/// The CLI transport for one Engine connection.
#[cfg(any(unix, windows))]
fn transport(context: &str, config: Option<&str>) -> Command {
    let mut command = Command::new("docker");
    if let Some(config) = config {
        command.args(["--config", config]);
    }
    command
        .args(["--context", context, "system", "dial-stdio"])
        .env_remove("DOCKER_HOST")
        .env_remove("DOCKER_CONTEXT");
    command
}

/// Runs the Engine request against `endpoint` while `server` relays its
/// connections. The server only ever ends with an error.
#[cfg(any(unix, windows))]
async fn relay(
    request: &Request,
    endpoint: &str,
    events: Option<&crate::stream::Events>,
    server: impl Future<Output = io::Result<std::convert::Infallible>>,
    responded: &AtomicBool,
) -> Result<serde_json::Value> {
    tokio::select! {
        result = crate::docker::execute(request, endpoint, events) => result,
        Err(error) = server => {
            // A mutation is written only after version negotiation and name
            // resolution, which both need an Engine response.
            let possibly_sent = request.mutates() && responded.load(Ordering::Relaxed);
            Err(Failure::new(if possibly_sent { "outcomeUnknown" } else { "dockerUnavailable" },
                error.to_string()))
        }
    }
}

/// Relays one Engine client connection through one CLI transport process and
/// sets `responded` once any byte from the CLI reaches the client. The
/// connection is closed when this returns, as `stream` is dropped.
#[cfg(any(unix, windows))]
async fn bridge(
    stream: impl AsyncRead + AsyncWrite,
    command: Command,
    responded: &AtomicBool,
) -> io::Result<()> {
    let (mut process, mut input, mut output, error) =
        crate::query_process::QueryProcess::spawn_piped(command)?;
    let (mut read, mut write) = tokio::io::split(stream);
    {
        let to_daemon = async {
            tokio::io::copy(&mut read, &mut input).await?;
            input.shutdown().await
        };
        let from_daemon = async {
            let mut buffer = vec![0u8; 8192];
            loop {
                let count = output.read(&mut buffer).await?;
                if count == 0 {
                    return Ok::<_, io::Error>(());
                }
                responded.store(true, Ordering::Relaxed);
                write.write_all(&buffer[..count]).await?;
            }
        };
        let drain_error = async {
            let mut bytes = Vec::new();
            error.take(65537).read_to_end(&mut bytes).await?;
            if bytes.len() > 65536 {
                return Err(io::Error::other("Docker transport stderr exceeds 64 KiB"));
            }
            Ok::<_, io::Error>(bytes)
        };
        let completion = async {
            let (status, stderr) = tokio::try_join!(process.wait(), drain_error)?;
            if !status.success() {
                return Err(io::Error::other(format!(
                    "Docker context transport exited {status}: {}",
                    String::from_utf8_lossy(&stderr).trim_end()
                )));
            }
            Ok(())
        };
        tokio::pin!(completion, to_daemon, from_daemon);
        let mut input_done = false;
        loop {
            tokio::select! {
                // A normally exited CLI may still have a finite stdout tail in its
                // pipe. Reaping the leader must not discard those response bytes.
                result = &mut completion => { result?; from_daemon.await?; break; },
                // End of output does not say why the CLI stopped. Its exit status
                // must be known before the client sees the stream close, or a
                // failed transport surfaces as the client's bare connection error.
                // `dial-stdio` closes stdout only as it exits; a CLI that lingered
                // would be bounded by the request deadline, which drops this future.
                result = &mut from_daemon => { result?; completion.await?; break; },
                result = &mut to_daemon, if !input_done => { result?; input_done = true; },
            }
        }
    }
    // A Unix socket half-closes here. A named pipe has no half-close: this
    // only flushes, and the client sees the end when the instance is dropped.
    match write.shutdown().await {
        // The Engine client may already have consumed a Connection: close
        // response and closed its end. That is a completed half-close.
        Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
        result => result,
    }
}

#[cfg(any(unix, windows))]
pub async fn execute(
    request: &Request,
    events: Option<&crate::stream::Events>,
) -> Result<serde_json::Value> {
    let context = request
        .context
        .as_deref()
        .ok_or_else(|| Failure::new("invalidRequest", "explicit Docker context required"))?;
    let config = request.docker_config.as_deref();
    let responded = AtomicBool::new(false);
    #[cfg(unix)]
    {
        let (socket, listener) =
            unix::PrivateSocket::create().map_err(|e| Failure::new("dockerUnavailable", e))?;
        let endpoint = socket.path.to_str().expect("ASCII private socket path");
        let server = unix::serve(listener, || transport(context, config), &responded);
        relay(request, endpoint, events, server, &responded).await
    }
    #[cfg(windows)]
    {
        let (pipe, listening) =
            pipe::PrivatePipe::create().map_err(|e| Failure::new("dockerUnavailable", e))?;
        let endpoint = pipe.endpoint();
        let server = pipe::serve(&pipe, listening, || transport(context, config), &responded);
        relay(request, &endpoint, events, server, &responded).await
    }
}

#[cfg(unix)]
mod unix {
    use super::{MAX_CONNECTIONS, bridge};
    use futures_util::{StreamExt, stream::FuturesUnordered};
    use std::{
        io::{self, Read},
        os::unix::fs::{DirBuilderExt, PermissionsExt},
        path::PathBuf,
        sync::atomic::AtomicBool,
    };
    use tokio::{net::UnixListener, process::Command};

    pub(super) struct PrivateSocket {
        directory: PathBuf,
        pub(super) path: PathBuf,
    }
    impl PrivateSocket {
        pub(super) fn create() -> io::Result<(Self, UnixListener)> {
            let mut random = [0u8; 16];
            std::fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
            let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
            // Keep the address below Darwin's 104-byte sockaddr_un bound.
            let directory = PathBuf::from(format!("/tmp/hamn-docker-{token}"));
            std::fs::DirBuilder::new().mode(0o700).create(&directory)?;
            let owner = Self {
                path: directory.join("engine.sock"),
                directory,
            };
            let listener = UnixListener::bind(&owner.path)?;
            std::fs::set_permissions(&owner.path, std::fs::Permissions::from_mode(0o600))?;
            Ok((owner, listener))
        }
    }
    impl Drop for PrivateSocket {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_dir(&self.directory);
        }
    }

    /// Accepts Engine connections and relays each through its own transport.
    pub(super) async fn serve(
        listener: UnixListener,
        transport: impl Fn() -> Command,
        responded: &AtomicBool,
    ) -> io::Result<std::convert::Infallible> {
        let mut connections = FuturesUnordered::new();
        loop {
            tokio::select! {
                accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                    let (stream, _) = accepted?;
                    connections.push(bridge(stream, transport(), responded));
                }
                Some(result) = connections.next(), if !connections.is_empty() => result?,
            }
        }
    }
}

/// The private named pipe. Microsoft documents the default named pipe
/// security descriptor as granting read access to Everyone and the anonymous
/// account, so every instance is created with an explicit descriptor instead.
#[cfg(windows)]
mod pipe {
    use super::{MAX_CONNECTIONS, bridge};
    use futures_util::{StreamExt, stream::FuturesUnordered};
    use std::{
        hash::{BuildHasher, RandomState},
        io, mem,
        os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
        ptr,
        sync::atomic::AtomicBool,
    };
    use tokio::{
        net::windows::named_pipe::{NamedPipeServer, ServerOptions},
        process::Command,
    };
    use windows_sys::Win32::{
        Foundation::LocalFree,
        Security::{
            Authorization::{
                ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
                SDDL_REVISION_1,
            },
            GetTokenInformation, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    pub(super) struct PrivatePipe {
        /// `\\.\pipe\…`
        pub(super) name: String,
        /// A self-relative security descriptor (owner and a protected DACL
        /// that allows only the current user), in 8-byte-aligned storage.
        /// Self-relative means position independent, so this copy is valid.
        descriptor: Vec<u64>,
    }

    impl PrivatePipe {
        /// Creates the first instance of a new pipe. The name is random so
        /// requests do not collide; it is not what protects the pipe. If any
        /// process already holds the name, creation fails (closed), and the
        /// DACL keeps other users from connecting or adding instances.
        pub(super) fn create() -> io::Result<(Self, NamedPipeServer)> {
            // `RandomState` keys come from the OS generator; std is the only
            // generator this crate's Windows features reach.
            let keys = RandomState::new();
            let token = format!("{:016x}{:016x}", keys.hash_one(0u8), keys.hash_one(1u8));
            Self::create_named(format!(
                r"\\.\pipe\hamn-docker-{}-{token}",
                std::process::id()
            ))
        }

        pub(super) fn create_named(name: String) -> io::Result<(Self, NamedPipeServer)> {
            let pipe = Self {
                name,
                descriptor: private_descriptor()?,
            };
            let first = pipe.instance(true)?;
            Ok((pipe, first))
        }

        /// The bollard endpoint for this pipe.
        pub(super) fn endpoint(&self) -> String {
            format!("npipe://{}", self.name.replace('\\', "/"))
        }

        /// A new listening instance with the private descriptor. Only the
        /// first passes `first_pipe_instance`, so it fails if the name exists.
        fn instance(&self, first: bool) -> io::Result<NamedPipeServer> {
            let attributes = SECURITY_ATTRIBUTES {
                nLength: mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.descriptor.as_ptr().cast_mut().cast(),
                bInheritHandle: 0,
            };
            // SAFETY: `attributes` and the descriptor it points to outlive the call.
            unsafe {
                ServerOptions::new()
                    .first_pipe_instance(first)
                    .reject_remote_clients(true)
                    .create_with_security_attributes_raw(
                        &self.name,
                        ptr::from_ref(&attributes).cast_mut().cast(),
                    )
            }
        }
    }

    /// Connects Engine clients and relays each through its own transport.
    ///
    /// Invariant: a listening instance exists before a connected one is
    /// handed to its bridge, so the name never lapses while this runs. A
    /// lapsed name could be created again by another process, and our next
    /// instance (not the first) would then join that process's pipe.
    pub(super) async fn serve(
        pipe: &PrivatePipe,
        mut listening: NamedPipeServer,
        transport: impl Fn() -> Command,
        responded: &AtomicBool,
    ) -> io::Result<std::convert::Infallible> {
        let mut connections = FuturesUnordered::new();
        loop {
            tokio::select! {
                connected = listening.connect(), if connections.len() < MAX_CONNECTIONS => {
                    connected?;
                    let stream = mem::replace(&mut listening, pipe.instance(false)?);
                    connections.push(bridge(stream, transport(), responded));
                }
                Some(result) = connections.next(), if !connections.is_empty() => result?,
            }
        }
    }

    /// `O:<user>D:P(A;;FA;;;<user>)`: the current user owns the pipe and is
    /// the only principal allowed any access. `P` blocks inherited entries.
    fn private_descriptor() -> io::Result<Vec<u64>> {
        let sid = sid_string(sid_of(&token_user()?))?;
        let sddl: Vec<u16> = format!("O:{sid}D:P(A;;FA;;;{sid})\0")
            .encode_utf16()
            .collect();
        let mut descriptor = ptr::null_mut();
        let mut size = 0;
        // SAFETY: `sddl` is NUL-terminated; `descriptor` receives a LocalAlloc block.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                &mut size,
            )
        })?;
        let _free = LocalBlock(descriptor);
        let mut copy = vec![0u64; (size as usize).div_ceil(8)];
        // SAFETY: the block holds `size` bytes and `copy` at least as many.
        unsafe {
            ptr::copy_nonoverlapping(
                descriptor.cast::<u8>(),
                copy.as_mut_ptr().cast(),
                size as usize,
            )
        };
        Ok(copy)
    }

    /// A `LocalAlloc` block released on drop.
    struct LocalBlock(*mut core::ffi::c_void);
    impl Drop for LocalBlock {
        fn drop(&mut self) {
            // SAFETY: the block came from a Win32 call that documents `LocalFree`.
            unsafe { LocalFree(self.0) };
        }
    }

    fn check(result: i32) -> io::Result<()> {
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

    /// The SID of a [`token_user`] buffer; valid while the buffer lives.
    pub(super) fn sid_of(buffer: &[u64]) -> PSID {
        // SAFETY: the buffer is aligned and was filled with a TOKEN_USER.
        unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    fn sid_string(sid: PSID) -> io::Result<String> {
        let mut text = ptr::null_mut();
        // SAFETY: `sid` is valid for the call; `text` receives a LocalAlloc block.
        check(unsafe { ConvertSidToStringSidW(sid, &mut text) })?;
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
        use std::time::{Duration, Instant};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::windows::named_pipe::{ClientOptions, NamedPipeClient},
        };
        use windows_sys::Win32::{
            Foundation::{ERROR_FILE_NOT_FOUND, WAIT_OBJECT_0},
            Security::{
                ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
                Authorization::{GetSecurityInfo, SE_KERNEL_OBJECT},
                DACL_SECURITY_INFORMATION, EqualSid, GetAce,
            },
            System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
        };

        /// `ACCESS_ALLOWED_ACE_TYPE` (winnt.h); its windows-sys feature is not enabled.
        const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
        const DEADLINE: Duration = Duration::from_secs(10);

        fn test_name(case: &str) -> String {
            format!(r"\\.\pipe\hamn-docker-test-{case}-{}", std::process::id())
        }

        /// Runs `client` while `server` relays; the server must not end first.
        async fn with_server<T>(
            server: impl Future<Output = io::Result<std::convert::Infallible>>,
            client: impl Future<Output = T>,
        ) -> T {
            tokio::select! {
                Err(error) = server => panic!("the relay ended: {error}"),
                result = tokio::time::timeout(Duration::from_secs(60), client) => result.expect("client finished in time"),
            }
        }

        async fn read_to_end(mut client: NamedPipeClient) -> Vec<u8> {
            let mut bytes = Vec::new();
            client
                .read_to_end(&mut bytes)
                .await
                .expect("read relayed bytes");
            bytes
        }

        /// Every ACE of the pipe's DACL allows the current user, and nothing
        /// else: no entry for Everyone, anonymous, or any other principal.
        #[tokio::test]
        async fn windows_context_pipe_denies_other_principals() {
            let (_pipe, server) = PrivatePipe::create().unwrap();
            let mut dacl: *mut ACL = ptr::null_mut();
            let mut descriptor = ptr::null_mut();
            // SAFETY: the server handle is open; out pointers are valid.
            let status = unsafe {
                GetSecurityInfo(
                    server.as_raw_handle(),
                    SE_KERNEL_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut dacl,
                    ptr::null_mut(),
                    &mut descriptor,
                )
            };
            assert_eq!(status, 0, "GetSecurityInfo");
            let _free = LocalBlock(descriptor);
            assert!(!dacl.is_null(), "a NULL DACL allows everyone");
            let user = token_user().unwrap();
            // SAFETY: `dacl` points into `descriptor`, alive until `_free` drops.
            let count = unsafe { (*dacl).AceCount };
            assert!(count >= 1, "an empty DACL would deny the user too");
            for index in 0..u32::from(count) {
                let mut ace = ptr::null_mut();
                // SAFETY: `index` is below the ACE count.
                check(unsafe { GetAce(dacl, index, &mut ace) }).unwrap();
                // SAFETY: every ACE starts with an ACE_HEADER.
                let header = unsafe { &*ace.cast::<ACE_HEADER>() };
                assert_eq!(header.AceType, ACCESS_ALLOWED_ACE_TYPE, "ACE {index} type");
                // SAFETY: an allowed ACE's SID starts at `SidStart`.
                let sid =
                    unsafe { ptr::addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart) };
                // SAFETY: both SIDs are valid for the call.
                assert_ne!(
                    unsafe { EqualSid(sid.cast(), sid_of(&user)) },
                    0,
                    "ACE {index} is for another SID"
                );
            }
        }

        /// A name that exists already, ours or squatted by another creator
        /// with the default descriptor, is never joined.
        #[tokio::test]
        async fn windows_context_pipe_rejects_a_second_instance() {
            let name = test_name("second");
            let (_pipe, _server) = PrivatePipe::create_named(name.clone()).unwrap();
            let error = PrivatePipe::create_named(name)
                .err()
                .expect("a second first instance fails");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");

            let squatted = test_name("squatted");
            let _squatter = ServerOptions::new().create(&squatted).unwrap();
            let error = PrivatePipe::create_named(squatted)
                .err()
                .expect("joining a squatted name fails");
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied, "{error}");
        }

        /// Two connections in a row, each through its own transport: bytes
        /// sent to the pipe reach the CLI's input and its output comes back.
        /// The second shows the name outlives a finished connection.
        #[tokio::test]
        async fn windows_context_bridge_relays_engine_bytes() {
            let (pipe, listening) = PrivatePipe::create_named(test_name("relay")).unwrap();
            let responded = AtomicBool::new(false);
            // Reads one line and echoes it, like a one-exchange Engine.
            let echo = || {
                let mut command = Command::new("cmd");
                command.args(["/v:on", "/c", "set /p line=& echo !line!"]);
                command
            };
            let server = serve(&pipe, listening, echo, &responded);
            let replies = with_server(server, async {
                let mut replies = Vec::new();
                for line in ["ping", "pong"] {
                    let mut client = ClientOptions::new().open(&pipe.name).expect("connect");
                    client
                        .write_all(format!("{line}\r\n").as_bytes())
                        .await
                        .unwrap();
                    replies.push(read_to_end(client).await);
                }
                replies
            })
            .await;
            assert_eq!(replies, [b"ping\r\n".to_vec(), b"pong\r\n".to_vec()]);
            assert!(responded.load(std::sync::atomic::Ordering::Relaxed));
        }

        /// Dropping the relay mid-connection ends the transport and its child,
        /// and the pipe name is gone once the client lets go.
        #[tokio::test]
        async fn windows_context_cancel_removes_pipe_and_processes() {
            let (pipe, listening) = PrivatePipe::create_named(test_name("cancel")).unwrap();
            let responded = AtomicBool::new(false);
            // Prints its own PID and a child's, then lingers.
            let script = "$c = Start-Process -FilePath cmd -ArgumentList '/c','ping -n 120 127.0.0.1 >NUL' \
                          -NoNewWindow -PassThru; [Console]::Out.Write(\"$PID $($c.Id)`n\"); \
                          [Console]::Out.Flush(); Start-Sleep -Seconds 120";
            let encoded = {
                use base64::Engine;
                let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
                base64::engine::general_purpose::STANDARD.encode(utf16)
            };
            let lingering = || {
                let mut command = Command::new("powershell");
                command.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]);
                command
            };
            let server = Box::pin(serve(&pipe, listening, lingering, &responded));
            let mut client = ClientOptions::new().open(&pipe.name).expect("connect");
            let (server, line) = {
                let mut server = server;
                let line = tokio::select! {
                    Err(error) = &mut server => panic!("the relay ended: {error}"),
                    line = tokio::time::timeout(Duration::from_secs(60), async {
                        let mut line = Vec::new();
                        while !line.ends_with(b"\n") {
                            let mut byte = [0u8; 1];
                            assert_eq!(client.read(&mut byte).await.unwrap(), 1, "transport output ended");
                            line.push(byte[0]);
                        }
                        line
                    }) => line.expect("transport started in time"),
                };
                (server, line)
            };
            let pids: Vec<u32> = String::from_utf8(line)
                .unwrap()
                .split_whitespace()
                .map(|p| p.parse().unwrap())
                .collect();
            assert_eq!(pids.len(), 2, "transport and child PIDs");
            let handles: Vec<OwnedHandle> = pids
                .iter()
                .map(|&pid| {
                    // SAFETY: plain call; the result is checked.
                    let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
                    assert!(
                        !raw.is_null(),
                        "open process {pid}: {}",
                        io::Error::last_os_error()
                    );
                    // SAFETY: a new handle this test owns.
                    unsafe { OwnedHandle::from_raw_handle(raw) }
                })
                .collect();

            drop(server);
            let deadline = Instant::now() + DEADLINE;
            for (pid, handle) in pids.iter().zip(&handles) {
                let left = deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis() as u32;
                // SAFETY: the handle is open.
                let waited = unsafe { WaitForSingleObject(handle.as_raw_handle(), left) };
                assert_eq!(
                    waited, WAIT_OBJECT_0,
                    "process {pid} still runs after cancel"
                );
            }
            drop(client);
            let error = ClientOptions::new()
                .open(&pipe.name)
                .expect_err("the pipe is gone");
            assert_eq!(
                error.raw_os_error(),
                Some(ERROR_FILE_NOT_FOUND as i32),
                "{error}"
            );
        }
    }
}
