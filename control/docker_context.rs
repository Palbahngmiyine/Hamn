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
        // tokio's `ChildStdin::shutdown` closes nothing (tokio 1.53.1
        // `io/blocking.rs:178`, `process/unix/mod.rs:314`). Unix keeps its
        // existing behavior: the input stays open until the bridge ends. A
        // named pipe has no half-close, so on Windows the end of input means
        // the client closed: drop the handle so the CLI sees it and exits.
        #[cfg(unix)]
        let to_daemon = async {
            tokio::io::copy(&mut read, &mut input).await?;
            input.shutdown().await
        };
        #[cfg(windows)]
        let to_daemon = async move {
            tokio::io::copy(&mut read, &mut input).await?;
            drop(input);
            Ok::<_, io::Error>(())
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
        relay_io(completion, to_daemon, from_daemon).await?;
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

/// Keep polling input and output independently until the CLI exits. The
/// request deadline bounds a transport that never reports its status.
#[cfg(any(unix, windows))]
async fn relay_io(
    completion: impl Future<Output = io::Result<()>>,
    to_daemon: impl Future<Output = io::Result<()>>,
    from_daemon: impl Future<Output = io::Result<()>>,
) -> io::Result<()> {
    tokio::pin!(completion, to_daemon, from_daemon);
    let mut input_done = false;
    let mut output_done = false;
    loop {
        tokio::select! {
            result = &mut completion => {
                result?;
                // Preserve any finite stdout tail after a successful exit.
                if !output_done {
                    from_daemon.await?;
                }
                return Ok(());
            },
            result = &mut from_daemon, if !output_done => {
                result?;
                // The CLI may still need stdin EOF before it can exit.
                output_done = true;
            },
            result = &mut to_daemon, if !input_done => {
                // A CLI rejecting a context may close stdin before its
                // status and stderr arrive. Keep the original diagnosis.
                if let Err(error) = result
                    && error.kind() != io::ErrorKind::BrokenPipe
                {
                    return Err(error);
                }
                input_done = true;
            },
        }
    }
}

#[cfg(all(test, any(unix, windows)))]
mod relay_tests {
    use super::*;
    use tokio::{
        sync::oneshot,
        time::{Duration, timeout},
    };

    #[tokio::test(start_paused = true)]
    async fn windows_context_input_closed_before_the_transport_reports_its_failure() {
        let (closed, wait) = oneshot::channel();
        let input = async move {
            closed.send(()).unwrap();
            Err(io::ErrorKind::BrokenPipe.into())
        };
        let status = async {
            wait.await.unwrap();
            Err(io::Error::other("transport exited 7: no such context"))
        };
        let result = relay_io(status, input, std::future::pending());
        let error = timeout(Duration::from_secs(1), result)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.to_string(), "transport exited 7: no such context");
    }

    #[tokio::test(start_paused = true)]
    async fn windows_context_unrelated_input_errors_stop_the_relay() {
        let input = async { Err(io::ErrorKind::ConnectionReset.into()) };
        let result = relay_io(std::future::pending(), input, std::future::pending());
        let error = timeout(Duration::from_secs(1), result)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
    }

    #[tokio::test(start_paused = true)]
    async fn windows_context_stdout_eof_still_forwards_client_close_to_cli() {
        let (output_done, wait_output) = oneshot::channel();
        let (input_done, wait_input) = oneshot::channel();
        let output = async move {
            output_done.send(()).unwrap();
            Ok(())
        };
        let input = async move {
            wait_output.await.unwrap();
            input_done.send(()).unwrap();
            Ok(())
        };
        let status = async move {
            wait_input.await.unwrap();
            Ok(())
        };
        let result = relay_io(status, input, output);
        timeout(Duration::from_secs(1), result)
            .await
            .unwrap()
            .unwrap();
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

/// Fills `bytes` from the generator of the system.
#[cfg_attr(target_os = "macos", allow(dead_code, reason = "used where services are containers"))]
pub fn random(bytes: &mut [u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    return unix::random(bytes);
    #[cfg(windows)]
    return pipe::random(bytes);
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
    pub(super) fn random(bytes: &mut [u8]) -> io::Result<()> {
        std::fs::File::open("/dev/urandom")?.read_exact(bytes)
    }
    impl PrivateSocket {
        pub(super) fn create() -> io::Result<(Self, UnixListener)> {
            let mut random = [0u8; 16];
            self::random(&mut random)?;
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
pub mod pipe {
    use super::{MAX_CONNECTIONS, bridge};
    use futures_util::{StreamExt, stream::FuturesUnordered};
    use std::{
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
                GetSecurityInfo, SDDL_REVISION_1, SE_KERNEL_OBJECT,
            },
            EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    pub struct PrivatePipe {
        /// `\\.\pipe\…`
        pub(super) name: String,
        /// A self-relative security descriptor (owner and a protected DACL
        /// that allows only the current user), in 8-byte-aligned storage.
        /// Self-relative means position independent, so this copy is valid.
        descriptor: Vec<u64>,
    }

    pub(super) fn random(bytes: &mut [u8]) -> io::Result<()> {
        // SAFETY: the pointer and the length are those of the slice.
        if unsafe { rtl_gen_random(bytes.as_mut_ptr(), bytes.len() as u32) } == 0 {
            return Err(io::Error::other("RtlGenRandom failed"));
        }
        Ok(())
    }

    impl PrivatePipe {
        /// Creates the first instance of a new pipe. The name is random so
        /// requests do not collide; it is not what protects the pipe. If any
        /// process already holds the name, creation fails (closed), and the
        /// DACL keeps other users from connecting or adding instances.
        pub(super) fn create() -> io::Result<(Self, NamedPipeServer)> {
            let mut random = [0u8; 16];
            self::random(&mut random)?;
            let token: String = random.iter().map(|b| format!("{b:02x}")).collect();
            Self::create_named(format!(
                r"\\.\pipe\hamn-docker-{}-{token}",
                std::process::id()
            ))
        }

        pub fn create_named(name: String) -> io::Result<(Self, NamedPipeServer)> {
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
        pub fn instance(&self, first: bool) -> io::Result<NamedPipeServer> {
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

    /// Whether this user made the pipe that a client is connected to.
    pub fn is_ours(client: &impl AsRawHandle) -> io::Result<bool> {
        let (mut owner, mut descriptor) = (ptr::null_mut(), ptr::null_mut());
        // SAFETY: the handle is open for reading, which READ_CONTROL is a part
        // of; the out pointers are valid.
        let status = unsafe {
            GetSecurityInfo(
                client.as_raw_handle(),
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let _free = LocalBlock(descriptor);
        let user = token_user()?;
        // SAFETY: `owner` points into `descriptor`, and both are valid SIDs.
        Ok(!owner.is_null() && unsafe { EqualSid(owner, sid_of(&user)) } != 0)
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
                    connections.push(relay_connection(stream, transport(), responded));
                }
                Some(result) = connections.next(), if !connections.is_empty() => result?,
            }
        }
    }

    /// One connected instance. Dropped before its relay succeeded (cancelled,
    /// past the deadline, or failed), it disconnects the client: mio's drop
    /// cancels reads but keeps a queued write (mio 1.2.3
    /// `sys/windows/named_pipe.rs:695`), which would hold the instance open
    /// for as long as the client neither reads nor closes. A relay that
    /// succeeded leaves that write to finish, so the response tail arrives.
    struct Connection {
        pipe: NamedPipeServer,
        relayed: bool,
    }
    impl Drop for Connection {
        fn drop(&mut self) {
            if !self.relayed {
                let _ = self.pipe.disconnect();
            }
        }
    }

    async fn relay_connection(
        pipe: NamedPipeServer,
        command: Command,
        responded: &AtomicBool,
    ) -> io::Result<()> {
        let mut connection = Connection {
            pipe,
            relayed: false,
        };
        let result = bridge(&mut connection.pipe, command, responded).await;
        connection.relayed = result.is_ok();
        result
    }

    // `RtlGenRandom`, the OS generator, under its export name. The windows-sys
    // features this crate enables have no generator.
    #[link(name = "advapi32")]
    unsafe extern "system" {
        #[link_name = "SystemFunction036"]
        fn rtl_gen_random(buffer: *mut u8, length: u32) -> u8;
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
        use std::{
            sync::atomic::Ordering,
            time::{Duration, Instant},
        };
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::windows::named_pipe::{ClientOptions, NamedPipeClient},
        };
        use windows_sys::Win32::{
            Foundation::{ERROR_FILE_NOT_FOUND, WAIT_OBJECT_0},
            Security::{
                ACCESS_ALLOWED_ACE, ACE_HEADER, ACL,
                DACL_SECURITY_INFORMATION, GetAce,
            },
            System::{
                Pipes::PeekNamedPipe,
                Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject},
            },
        };

        /// `ACCESS_ALLOWED_ACE_TYPE` (winnt.h); its windows-sys feature is not enabled.
        const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
        /// How long an observable cleanup may take.
        const DEADLINE: Duration = Duration::from_secs(10);
        /// How long a PowerShell transport may take to start on a CI runner.
        const START_DEADLINE: Duration = Duration::from_secs(60);
        /// tokio's default `ServerOptions::out_buffer_size`.
        const OUT_BUFFER: u32 = 65536;

        fn test_name(case: &str) -> String {
            format!(r"\\.\pipe\hamn-docker-test-{case}-{}", std::process::id())
        }

        /// A transport that runs `script` in PowerShell.
        fn powershell(script: &str) -> impl Fn() -> Command {
            use base64::Engine;
            let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
            move || {
                let mut command = Command::new("powershell");
                command.args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]);
                command
            }
        }

        /// Runs `client` while `server` relays; the server must not end first.
        async fn with_server<T>(
            server: &mut (impl Future<Output = io::Result<std::convert::Infallible>> + Unpin),
            client: impl Future<Output = T>,
        ) -> T {
            tokio::select! {
                Err(error) = server => panic!("the relay ended: {error}"),
                result = tokio::time::timeout(START_DEADLINE, client) => result.expect("client finished in time"),
            }
        }

        /// Waits, letting the runtime run, until `done` holds or `DEADLINE`
        /// passes. Only for states with no OS event to wait on (a pipe name's
        /// absence, a buffer's fill): `done` decides, the delay only spaces
        /// out the checks.
        async fn eventually(what: &str, mut done: impl FnMut() -> bool) {
            let deadline = Instant::now() + DEADLINE;
            while !done() {
                assert!(Instant::now() < deadline, "{what} within {DEADLINE:?}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        async fn read_line(client: &mut NamedPipeClient) -> String {
            let mut line = Vec::new();
            while !line.ends_with(b"\n") {
                let mut byte = [0u8; 1];
                assert_eq!(
                    client.read(&mut byte).await.unwrap(),
                    1,
                    "transport output ended"
                );
                line.push(byte[0]);
            }
            String::from_utf8(line).unwrap()
        }

        fn open_process(pid: u32) -> OwnedHandle {
            // SAFETY: plain call; the result is checked.
            let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
            assert!(
                !raw.is_null(),
                "open process {pid}: {}",
                io::Error::last_os_error()
            );
            // SAFETY: a new handle this test owns.
            unsafe { OwnedHandle::from_raw_handle(raw) }
        }

        /// Waits for `process` to exit, at most `DEADLINE`, on a blocking
        /// thread so the runtime keeps relaying meanwhile.
        async fn exits(what: &str, process: &OwnedHandle) {
            // The wait owns its own handle: it may outlive this future.
            let process = process.try_clone().unwrap();
            let waited = tokio::task::spawn_blocking(move || {
                // SAFETY: `process` is open for the whole wait.
                unsafe { WaitForSingleObject(process.as_raw_handle(), DEADLINE.as_millis() as u32) }
            })
            .await
            .unwrap();
            assert_eq!(waited, WAIT_OBJECT_0, "{what} within {DEADLINE:?}");
        }

        fn available(client: &NamedPipeClient) -> u32 {
            let mut bytes = 0;
            // SAFETY: the client handle is open; only the byte count is asked for.
            check(unsafe {
                PeekNamedPipe(
                    client.as_raw_handle(),
                    ptr::null_mut(),
                    0,
                    ptr::null_mut(),
                    &mut bytes,
                    ptr::null_mut(),
                )
            })
            .unwrap();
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
            // Reads one line and echoes it, like a one-exchange Engine. `/d`
            // skips the user's `AutoRun`, which could print first.
            let echo = || {
                let mut command = Command::new("cmd");
                command.args(["/d", "/v:on", "/c", "set /p line=& echo !line!"]);
                command
            };
            let mut server = Box::pin(serve(&pipe, listening, echo, &responded));
            let replies = with_server(&mut server, async {
                let mut replies = Vec::new();
                for line in ["ping", "pong"] {
                    let mut client = ClientOptions::new().open(&pipe.name).expect("connect");
                    client
                        .write_all(format!("{line}\r\n").as_bytes())
                        .await
                        .unwrap();
                    let mut bytes = Vec::new();
                    client
                        .read_to_end(&mut bytes)
                        .await
                        .expect("read relayed bytes");
                    replies.push(bytes);
                }
                replies
            })
            .await;
            assert_eq!(replies, [b"ping\r\n".to_vec(), b"pong\r\n".to_vec()]);
            assert!(responded.load(Ordering::Relaxed));
        }

        /// A client that closes its connection ends that connection's
        /// transport: the CLI gets the end of its input, as `dial-stdio`
        /// needs to finish. Before the fix its stdin stayed open.
        #[tokio::test]
        async fn windows_context_closed_connection_ends_its_transport() {
            let (pipe, listening) = PrivatePipe::create_named(test_name("closed")).unwrap();
            let responded = AtomicBool::new(false);
            // Prints its PID, then exits only at the end of its input.
            let transport = powershell(
                "[Console]::Out.Write(\"$PID`n\"); [Console]::Out.Flush(); \
                 [Console]::In.ReadToEnd() | Out-Null",
            );
            let mut server = Box::pin(serve(&pipe, listening, transport, &responded));
            with_server(&mut server, async {
                let mut client = ClientOptions::new().open(&pipe.name).expect("connect");
                let process = open_process(read_line(&mut client).await.trim().parse().unwrap());
                drop(client);
                exits("the transport exits", &process).await;
            })
            .await;
        }

        /// Cancelling the relay while the client has stopped reading (so a
        /// write to it is queued) ends the transport and its child, cuts the
        /// client off although it still holds its handle, and the name is gone
        /// once the client lets go.
        #[tokio::test]
        async fn windows_context_cancel_removes_pipe_and_processes() {
            let (pipe, listening) = PrivatePipe::create_named(test_name("cancel")).unwrap();
            let responded = AtomicBool::new(false);
            // Prints its own PID and a child's, then writes until it blocks. No
            // cmdlet: the first one makes PowerShell look through every module
            // that is installed, which can take long on a busy CI runner.
            let transport = powershell(
                "$i = [Diagnostics.ProcessStartInfo]::new('cmd', '/d /c ping -n 120 127.0.0.1 >NUL'); \
                 $i.UseShellExecute = $false; $c = [Diagnostics.Process]::Start($i); [Console]::Out.Write(\"$PID $($c.Id)`n\"); \
                 [Console]::Out.Flush(); $x = 'x' * 65536; while ($true) { [Console]::Out.Write($x) }",
            );
            let mut server = Box::pin(serve(&pipe, listening, transport, &responded));
            let (mut client, processes) = with_server(&mut server, async {
                let mut client = ClientOptions::new().open(&pipe.name).expect("connect");
                let line = read_line(&mut client).await;
                let processes: Vec<OwnedHandle> = line
                    .split_whitespace()
                    .map(|pid| open_process(pid.parse().unwrap()))
                    .collect();
                assert_eq!(processes.len(), 2, "transport and child PIDs: {line}");
                // The pipe's buffer toward the client is full, so the relay's
                // next write is queued, not done.
                eventually("the client's buffer fills", || {
                    available(&client) >= OUT_BUFFER
                })
                .await;
                (client, processes)
            })
            .await;

            drop(server);
            for process in &processes {
                exits("a relay process exits after cancel", process).await;
            }
            let cut_off = tokio::time::timeout(DEADLINE, async {
                let mut cut_off = false;
                for _ in 0..2 {
                    // The first write may still fit the pipe's inbound buffer.
                    cut_off |= client.write_all(&[0u8; 1]).await.is_err();
                }
                cut_off
            })
            .await
            .expect("writes to a cancelled relay settle in time");
            assert!(
                cut_off,
                "the cancelled relay still holds the client's instance"
            );
            drop(client);
            eventually("the pipe name is gone", || {
                ClientOptions::new()
                    .open(&pipe.name)
                    .is_err_and(|error| error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32))
            })
            .await;
        }
    }
}
