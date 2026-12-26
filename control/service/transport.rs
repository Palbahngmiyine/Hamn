//! One connection to an engine for each request, below bollard: a Unix socket,
//! a named pipe, a child (`wsl.exe`), or TCP for the fake engine. Counts the
//! bytes of an answer; knows nothing of what they say. Private to `engine`,
//! which says how long a call may take.
//!
//! Dropping a request, its answer or its stream closes the connection.
use super::{engine::Reach, store::Place};
use crate::platform::wsl_parse;
use bollard::{BollardRequest, ClientVersion, Docker, body_full, errors::Error};
use hyper::{
    Request, Response, StatusCode,
    body::{Body, Incoming},
    client::conn::http1,
    header::{CONNECTION, HOST, HeaderValue, UPGRADE},
    http::request::Builder,
};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use std::{
    future::poll_fn,
    io,
    pin::{Pin, pin},
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf},
    process::{ChildStdin, ChildStdout, Command},
};
use tokio_util::task::AbortOnDropHandle;

/// The API of all requests: that of Docker 25.
pub const API: ClientVersion = ClientVersion { major_version: 1, minor_version: 44 };
/// The same in front of a path.
pub const PREFIX: &str = "/v1.44";
/// The most bytes of one answer with its head, `policy::engine::ANSWER_MAX`.
/// Not for what is read piece by piece: `attach`, `archive`, and the progress of
/// an import, unless the engine refuses them.
pub const ANSWER_MAX: usize = super::policy::engine::ANSWER_MAX;
/// To open a connection. A pipe can be busy, and a computer that is short of
/// memory slow; everything else opens at once or not at all.
const CONNECT: Duration = Duration::from_secs(10);

/// From the connection to the head of an answer; for the rest there is no limit
/// here. The head for a `stop` comes only after its grace, so a grace of 100 s
/// or more needs a higher number.
const HEAD_SECONDS: u64 = 120;

/// What `Fault::Unreached` is made of: no connection. Any other I/O error came
/// after the request may have been sent, and is `Fault::Unanswered` for a
/// question and `Fault::Unknown` for a change.
#[derive(Debug)]
pub struct NoConnection(pub io::Error);
impl std::fmt::Display for NoConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for NoConnection {}

/// What a child said instead of an answer, where that does not show whether the
/// request had been sent. At most `SAID_MAX` characters, all printable.
#[derive(Debug)]
struct Said(String);
impl std::fmt::Display for Said {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for Said {}

/// The answer has more than `ANSWER_MAX` bytes; the rest was not read.
#[derive(Debug)]
struct TooLarge;
impl std::fmt::Display for TooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the answer has more than {ANSWER_MAX} bytes")
    }
}
impl std::error::Error for TooLarge {}

/// The `NoConnection` in an error of bollard.
pub fn unreached(error: &Error) -> Option<&NoConnection> {
    marked(error)
}
/// The words of `wsl.exe` or of `docker` in the distribution, in an error of
/// bollard that is not `unreached`.
pub fn said(error: &Error) -> Option<&str> {
    marked::<Said>(error).map(|said| said.0.as_str())
}
/// Whether an answer came, but not all of it was read because of its size.
pub fn too_large(error: &Error) -> bool {
    marked::<TooLarge>(error).is_some()
}
/// The error of this file in one of bollard, which hands through its own
/// causes: only the I/O error itself has what was put into it.
fn marked<E: std::error::Error + 'static>(error: &Error) -> Option<&E> {
    let error = match error {
        Error::IOError { err } => err,
        Error::HyperResponseError { err } => std::error::Error::source(err)?.downcast_ref::<io::Error>()?,
        _ => return None,
    };
    error.get_ref()?.downcast_ref()
}

/// API 1.44, origin-form requests, `Host: docker`, HTTP/1.1 with upgrades.
/// Shutdown ends the standard input of a child; a drop kills it. A named pipe
/// has no such half: there only a drop ends the input.
pub fn client(reach: &Reach) -> Result<Docker, Error> {
    let reach = reach.clone();
    let transport = move |mut request: BollardRequest| {
        let reach = reach.clone();
        async move {
            // bollard leaves the version out, and the engine would take that
            // for its newest one.
            let path = request.uri().path_and_query().map_or("/", |path| path.as_str());
            if !path.starts_with(PREFIX) {
                *request.uri_mut() = format!("{PREFIX}{path}").parse()?;
            }
            send(open(&reach).await?, request).await
        }
    };
    // The address is not used; bollard wants one to build a URI.
    Docker::connect_with_custom_transport(transport, Some("http://docker"), HEAD_SECONDS, &API)
}

/// A GET whose whole answer is given as bytes. `path` has the version.
pub async fn raw(reach: &Reach, path: &str) -> Result<Vec<u8>, Error> {
    whole(ask(reach, Request::get(path)).await?).await
}

/// A POST after whose `101` the connection is a stream in both directions.
pub async fn switch(reach: &Reach, path: &str) -> Result<impl AsyncRead + AsyncWrite + Send + 'static, Error> {
    let response = ask(reach, Request::post(path).header(CONNECTION, "Upgrade").header(UPGRADE, "tcp")).await?;
    let status = response.status();
    if status == StatusCode::SWITCHING_PROTOCOLS {
        return Ok(TokioIo::new(hyper::upgrade::on(response).await?));
    }
    // What a success says instead has no limit, and nobody needs it.
    if !status.is_success() {
        whole(response).await?;
    }
    Err(Error::DockerResponseServerError { status_code: status.as_u16(), message: "it opened no stream".into() })
}

async fn ask(reach: &Reach, request: Builder) -> Result<Response<Incoming>, Error> {
    send(open(reach).await?, request.body(body_full(Vec::new().into()))?).await
}

/// The body of a success, or the refusal in the words of the engine.
async fn whole(response: Response<Incoming>) -> Result<Vec<u8>, Error> {
    #[derive(Deserialize)]
    struct Refusal {
        message: String,
    }
    let status = response.status();
    let (mut body, mut bytes) = (pin!(response.into_body()), Vec::new());
    while let Some(frame) = poll_fn(|context| body.as_mut().poll_frame(context)).await {
        if let Ok(piece) = frame?.into_data() {
            bytes.extend_from_slice(&piece);
        }
    }
    if status.is_success() {
        return Ok(bytes);
    }
    let message = serde_json::from_slice::<Refusal>(&bytes).map(|refusal| refusal.message);
    Err(Error::DockerResponseServerError { status_code: status.as_u16(), message: message.unwrap_or_default() })
}

async fn send(stream: Stream, request: BollardRequest) -> Result<Response<Incoming>, Error> {
    let (mut head, body) = request.into_parts();
    let left = Arc::new(AtomicUsize::new(if endless(head.uri.path()) { usize::MAX } else { ANSWER_MAX }));
    head.uri = head.uri.path_and_query().map_or("/", |path| path.as_str()).parse()?;
    head.headers.insert(HOST, HeaderValue::from_static("docker"));
    let (mut sender, connection) = http1::handshake(TokioIo::new(Counted { stream, left: left.clone() })).await?;
    tokio::spawn(connection.with_upgrades());
    let response = sender.send_request(Request::from_parts(head, body)).await?;
    // Such a request can be refused, and the words of a refusal are read whole.
    if !response.status().is_success() && response.status() != StatusCode::SWITCHING_PROTOCOLS {
        left.fetch_min(ANSWER_MAX, Ordering::Relaxed);
    }
    Ok(response)
}

/// Whether the success of a request of this path may be of any size.
fn endless(path: &str) -> bool {
    let parts: Vec<_> = path.strip_prefix(PREFIX).unwrap_or(path).split('/').collect();
    matches!(parts[..], ["", "containers", _, "attach" | "archive"] | ["", "images", "create"])
}

trait Duplex: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Duplex for T {}
type Stream = Box<dyn Duplex>;

async fn open(reach: &Reach) -> io::Result<Stream> {
    let opening = async {
        Ok::<Stream, io::Error>(match reach {
            #[cfg(unix)]
            Reach::Place(Place::Unix(path)) => Box::new(tokio::net::UnixStream::connect(path).await?),
            #[cfg(windows)]
            Reach::Place(Place::Pipe(name)) => Box::new(pipe(name).await?),
            Reach::Place(Place::Wsl { distribution, socket }) => Box::new(Child::start(wsl(distribution, socket))?),
            #[cfg(test)]
            Reach::Tcp(address) => Box::new(tokio::net::TcpStream::connect(address).await?),
            #[cfg(not(unix))]
            Reach::Place(Place::Unix(_)) => return Err(io::ErrorKind::Unsupported.into()),
            #[cfg(not(windows))]
            Reach::Place(Place::Pipe(_)) => return Err(io::ErrorKind::Unsupported.into()),
        })
    };
    let opened = tokio::time::timeout(CONNECT, opening).await;
    opened
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
        .map_err(|error| io::Error::new(error.kind(), NoConnection(error)))
}

/// The engine makes a new end of its pipe after each client, so all of them
/// can be taken for a moment.
#[cfg(windows)]
async fn pipe(name: &str) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    use windows_sys::Win32::Foundation::ERROR_PIPE_BUSY;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(format!(r"\\.\pipe\{name}")) {
            Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            opened => return opened,
        }
    }
}

/// `--host` says which engine, whatever context is chosen in the distribution.
fn wsl(distribution: &str, socket: &str) -> Command {
    let mut command = Command::new("wsl.exe");
    command
        .args(["--distribution", distribution, "--exec", "docker", "--host"])
        .arg(format!("unix://{socket}"))
        .args(["system", "dial-stdio"])
        .env("WSL_UTF8", "1");
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    command
}

/// The standard streams of a child as one connection. A child that ends without
/// an answer has said why, `wsl.exe` on standard output and all others on
/// standard error: the first read gives that as its error.
struct Child {
    input: Option<ChildStdin>,
    output: ChildStdout,
    /// Until the first bytes of an answer have been handed on.
    beginning: Option<Beginning>,
    /// Reads all of standard error for as long as the child runs, so that nothing
    /// there can block or end it, and gives its first `SAID_BYTES`.
    errors: AbortOnDropHandle<Vec<u8>>,
    _process: tokio::process::Child,
}
struct Beginning {
    /// Not handed on yet.
    output: Vec<u8>,
    /// `output` began with `HTTP`.
    is_answer: bool,
}
/// How every answer begins.
const HTTP: &[u8] = b"HTTP/";
/// The most bytes of each stream that are kept to find out why there is no
/// answer.
const SAID_BYTES: usize = 4096;
/// The most characters of that in a message.
const SAID_MAX: usize = 300;
impl Child {
    fn start(mut command: Command) -> io::Result<Self> {
        let mut process =
            command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn()?;
        let output = process.stdout.take().ok_or(io::ErrorKind::BrokenPipe)?;
        let mut errors = process.stderr.take().ok_or(io::ErrorKind::BrokenPipe)?;
        let errors = tokio::spawn(async move {
            let mut kept = Vec::new();
            let _ = (&mut errors).take(SAID_BYTES as u64).read_to_end(&mut kept).await;
            let _ = tokio::io::copy(&mut errors, &mut tokio::io::sink()).await;
            kept
        });
        let beginning = Some(Beginning { output: Vec::new(), is_answer: false });
        Ok(Self { input: process.stdin.take(), output, beginning, errors: AbortOnDropHandle::new(errors), _process: process })
    }
}
impl AsyncRead for Child {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        while let Some(beginning) = &mut this.beginning {
            let (mut bytes, said) = ([0; 512], &mut beginning.output);
            // It may have come in pieces, and `buffer` may be smaller.
            beginning.is_answer |= said.starts_with(HTTP);
            if beginning.is_answer {
                let count = said.len().min(buffer.remaining());
                buffer.put_slice(&said[..count]);
                said.drain(..count);
                if said.is_empty() {
                    this.beginning = None;
                }
                return Poll::Ready(Ok(()));
            }
            let mut piece = ReadBuf::new(&mut bytes);
            ready!(Pin::new(&mut this.output).poll_read(context, &mut piece))?;
            if piece.filled().is_empty() {
                let errors = ready!(Pin::new(&mut this.errors).poll(context)).unwrap_or_default();
                return Poll::Ready(Err(no_answer(said, &errors)));
            }
            let room = SAID_BYTES.saturating_sub(said.len());
            said.extend_from_slice(&piece.filled()[..piece.filled().len().min(room)]);
        }
        Pin::new(&mut this.output).poll_read(context, buffer)
    }
}
impl Child {
    /// A child that ended at once does not read the request. Why it ended is
    /// what the next read tells.
    fn unless_it_ended<T>(&self, written: Poll<io::Result<T>>, all: T) -> Poll<io::Result<T>> {
        match written {
            Poll::Ready(Err(error)) if self.beginning.is_some() && error.kind() == io::ErrorKind::BrokenPipe => {
                Poll::Ready(Ok(all))
            }
            written => written,
        }
    }
}
impl AsyncWrite for Child {
    fn poll_write(mut self: Pin<&mut Self>, context: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        let Some(input) = &mut self.input else { return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())) };
        let written = Pin::new(input).poll_write(context, bytes);
        self.unless_it_ended(written, bytes.len())
    }
    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        let Some(input) = &mut self.input else { return Poll::Ready(Ok(())) };
        let flushed = Pin::new(input).poll_flush(context);
        self.unless_it_ended(flushed, ())
    }
    /// Closed is a pipe only when it is dropped.
    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.as_mut().poll_flush(context))?;
        self.input = None;
        Poll::Ready(Ok(()))
    }
}
/// Why a child gave no answer. `NoConnection` only for the words that `wsl.exe`
/// and `docker system dial-stdio` have before they are connected: after those the
/// engine may have done what it was asked for. `docker` speaks English always, and
/// of the words of `wsl.exe` only the code in the last line is not translated.
pub fn no_answer(output: &[u8], errors: &[u8]) -> io::Error {
    let text = |bytes| wsl_parse::decode(bytes).unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned());
    let (output, errors) = (text(output), text(errors));
    let has = |words: &str| output.contains(words) || errors.contains(words);
    let (kind, why) = if has("execvpe(docker) failed: No such file") || has("could not be found in this WSL") {
        (io::ErrorKind::NotFound, "it has no docker command; install Docker Engine in the distribution")
    } else if has("connect: permission denied") || has("permission denied while trying to connect") {
        let why = "its user has no permission for this socket; add the user to the group docker there, then stop the distribution once";
        (io::ErrorKind::PermissionDenied, why)
    } else if ["connect: no such file or directory", "connect: connection refused", "Is the docker daemon running"].into_iter().any(has) {
        let why = "the engine is not on; start it in the distribution, for example with: sudo systemctl enable --now docker";
        (NOT_ON, why)
    } else if has("WSL_E_DISTRO_NOT_FOUND") {
        (io::ErrorKind::NotFound, "WSL has no distribution of this name")
    } else {
        let said = if errors.trim().is_empty() { &output } else { &errors };
        let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
        let said: String = said.chars().filter(|letter| !letter.is_control()).take(SAID_MAX).collect();
        // Before anything runs in the distribution.
        if has("Wsl/Service/CreateInstance/") {
            let why = format!("the distribution does not start: {said}");
            return io::Error::other(NoConnection(io::Error::other(why)));
        }
        return if said.is_empty() { io::ErrorKind::UnexpectedEof.into() } else { io::Error::other(Said(said)) };
    };
    io::Error::new(kind, NoConnection(io::Error::new(kind, why)))
}
/// The kind of a `NoConnection` where nobody listens at the socket. An engine
/// whose distribution was just started says so for a while.
pub const NOT_ON: io::ErrorKind = io::ErrorKind::ConnectionRefused;

/// Gives at most `left` bytes, then an error.
struct Counted {
    stream: Stream,
    left: Arc<AtomicUsize>,
}
impl AsyncRead for Counted {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        ready!(Pin::new(&mut self.stream).poll_read(context, buffer))?;
        let read = buffer.filled().len() - before;
        let taken = self.left.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| left.checked_sub(read));
        taken.map_err(|_| io::Error::other(TooLarge))?;
        Poll::Ready(Ok(()))
    }
}
impl AsyncWrite for Counted {
    fn poll_write(mut self: Pin<&mut Self>, context: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

/// An engine of a few lines, for the tests of this file and of `engine`.
#[cfg(test)]
pub mod small {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::{TcpListener, TcpStream},
    };

    /// `head` with the line of the request, as it was sent.
    pub struct Asked {
        pub head: String,
        pub body: Vec<u8>,
    }

    /// Calls `answer` for each connection, once it has sent a whole request.
    pub async fn serve<A: Future<Output = ()> + Send>(
        answer: impl Fn(Asked, TcpStream) -> A + Clone + Send + 'static,
    ) -> Reach {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let answer = answer.clone();
                tokio::spawn(async move {
                    let mut stream = BufReader::new(stream);
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        if stream.read_line(&mut head).await.unwrap() == 0 {
                            return;
                        }
                    }
                    let length = head.to_lowercase();
                    let length = length.lines().find_map(|line| line.strip_prefix("content-length:"));
                    let mut body = vec![0; length.map_or(0, |length| length.trim().parse().unwrap())];
                    stream.read_exact(&mut body).await.unwrap();
                    answer(Asked { head, body }, stream.into_inner()).await;
                });
            }
        });
        Reach::Tcp(address)
    }

    /// Always the same bytes, then the end of the connection.
    pub async fn says(answer: impl Into<Vec<u8>>) -> Reach {
        let answer = answer.into();
        serve(move |_, mut stream| {
            let answer = answer.clone();
            async move { stream.write_all(&answer).await.unwrap() }
        })
        .await
    }

    pub fn http(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} Small\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{small::*, *};
    use std::sync::Mutex;
    use tokio::{
        io::AsyncWriteExt,
        sync::mpsc,
        time::timeout,
    };

    const SOON: Duration = Duration::from_secs(10);
    const HTTP_101: &str = "HTTP/1.1 101 UPGRADED\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n";

    #[tokio::test]
    async fn a_request_is_what_an_engine_expects() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let heads = seen.clone();
        let reach = serve(move |asked, mut stream| {
            heads.lock().unwrap().push(asked.head);
            async move { stream.write_all(http(200, "[]").as_bytes()).await.unwrap() }
        })
        .await;
        assert_eq!(raw(&reach, "/version").await.unwrap(), b"[]");
        assert!(client(&reach).unwrap().list_networks(None).await.unwrap().is_empty());
        let seen = seen.lock().unwrap();
        for (head, line) in seen.iter().zip(["GET /version HTTP/1.1", "GET /v1.44/networks HTTP/1.1"]) {
            assert_eq!(head.lines().next(), Some(line));
            assert_eq!(head.to_lowercase().matches("host: docker\r\n").count(), 1, "{head}");
        }
        assert_eq!(seen.len(), 2);
    }

    #[tokio::test]
    async fn no_connection_is_told_from_one_that_broke() {
        // The port is free again, so nothing answers there.
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let error = raw(&Reach::Tcp(free), "/version").await.unwrap_err();
        assert_eq!(unreached(&error).unwrap().0.kind(), io::ErrorKind::ConnectionRefused);
        let error = client(&Reach::Tcp(free)).unwrap().list_networks(None).await.unwrap_err();
        assert!(unreached(&error).is_some(), "{error:?}");
        for place in [Place::Unix("/nowhere/docker.sock".into()), Place::Pipe("hamn-nothing-has-this-name".into())] {
            let error = raw(&Reach::Place(place), "/version").await.unwrap_err();
            assert!(unreached(&error).is_some(), "{error:?}");
        }
        for half in ["", "HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n[", "no HTTP\r\n\r\n"] {
            let error = client(&says(half).await).unwrap().list_networks(None).await.unwrap_err();
            assert!(unreached(&error).is_none() && !too_large(&error), "{half:?}: {error:?}");
        }
    }

    #[tokio::test]
    async fn an_answer_ends_at_the_limit_and_a_stream_does_not() {
        let endless_answer = |head: &'static str| async move {
            serve(move |_, mut stream| async move {
                let _ = stream.write_all(head.as_bytes()).await;
                for _ in 0..2 * ANSWER_MAX / 1024 {
                    if stream.write_all(&[b' '; 1024]).await.is_err() {
                        return;
                    }
                }
            })
            .await
        };
        const OK: &str = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
        let reach = endless_answer(OK).await;
        assert!(too_large(&raw(&reach, "/info").await.unwrap_err()));
        assert!(too_large(&client(&reach).unwrap().list_networks(None).await.unwrap_err()));
        // An error and a head without an end are answers too.
        let refusal = endless_answer("HTTP/1.1 500 No\r\nConnection: close\r\n\r\n").await;
        assert!(too_large(&raw(&refusal, "/info").await.unwrap_err()));

        let whole = raw(&reach, "/v1.44/containers/a/archive").await.unwrap();
        assert_eq!(whole.len(), 2 * ANSWER_MAX);
        let mut stream = pin!(switch(&endless_answer(HTTP_101).await, "/v1.44/containers/a/attach").await.unwrap());
        assert_eq!(tokio::io::copy(&mut stream, &mut tokio::io::sink()).await.unwrap(), 2 * ANSWER_MAX as u64);
    }

    /// A success without a stream, whose body may be of any size.
    #[tokio::test]
    async fn what_comes_instead_of_a_stream_is_not_read() {
        let reach = serve(|_, mut stream| async move {
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n").await;
            while stream.write_all(&[b' '; 1024]).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
        let error = timeout(SOON, switch(&reach, "/v1.44/containers/a/attach")).await.expect("it reads on").err();
        assert!(matches!(error, Some(Error::DockerResponseServerError { status_code: 200, .. })), "{error:?}");
    }

    /// Also from a request whose success may have any size.
    #[tokio::test]
    async fn a_refusal_ends_at_the_limit() {
        const ALL: usize = 8 * ANSWER_MAX;
        for path in ["attach", "wait", "archive", "start"].map(|call| format!("/v1.44/containers/a/{call}")) {
            let refusal = serve(|_, mut stream| async move {
                let head = format!("HTTP/1.1 500 No\r\nContent-Length: {ALL}\r\n\r\n");
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&vec![b' '; ALL]).await;
            })
            .await;
            assert!(too_large(&raw(&refusal, &path).await.unwrap_err()), "{path}");
            assert!(too_large(&switch(&refusal, &path).await.err().unwrap()), "{path}");
        }
    }

    #[test]
    fn only_what_is_read_in_pieces_has_no_limit() {
        assert_eq!(PREFIX, format!("/v{API}"));
        for path in ["/v1.44/containers/a/attach", "/containers/a/archive", "/v1.44/images/create"] {
            assert!(endless(path), "{path}");
        }
        for path in [
            "/",
            "/v1.44/containers/a/wait",
            "/info",
            "/v1.44/containers/wait/json",
            "/v1.44/volumes/wait",
            "/v1.44/networks/archive",
            "/v1.44/networks/create",
            "/v1.44/containers/create",
            "/v1.44/images/create/json",
            "/volumes/a/wait",
        ] {
            assert!(!endless(path), "{path}");
        }
    }

    #[tokio::test]
    async fn a_refusal_has_the_words_of_the_engine() {
        for (body, words) in [(r#"{"message":"no such thing"}"#, "no such thing"), ("<html>", ""), ("", "")] {
            let reach = says(http(404, body)).await;
            for error in [raw(&reach, "/info").await.err(), switch(&reach, "/v1.44/containers/a/attach").await.err()] {
                let Some(Error::DockerResponseServerError { status_code: 404, message }) = error else {
                    panic!("{error:?}")
                };
                assert_eq!(message, words);
            }
        }
        let error = switch(&says(http(200, "")).await, "/v1.44/containers/a/attach").await.err();
        assert!(matches!(error, Some(Error::DockerResponseServerError { status_code: 200, .. })), "{error:?}");
    }

    /// What reaches a stream after `shutdown`, and what came with the `101`.
    async fn talk(stream: impl AsyncRead + AsyncWrite) -> Vec<u8> {
        let mut stream = pin!(stream);
        stream.write_all(b"question").await.unwrap();
        stream.shutdown().await.unwrap();
        let mut answer = Vec::new();
        timeout(SOON, stream.read_to_end(&mut answer)).await.expect("its input never ended").unwrap();
        answer
    }

    #[tokio::test]
    async fn a_stream_ends_in_one_direction_and_goes_on_in_the_other() {
        let reach = serve(|_, mut stream| async move {
            stream.write_all(format!("{HTTP_101}first ").as_bytes()).await.unwrap();
            let mut input = Vec::new();
            stream.read_to_end(&mut input).await.unwrap();
            stream.write_all(&input).await.unwrap();
        })
        .await;
        assert_eq!(talk(switch(&reach, "/v1.44/containers/a/attach").await.unwrap()).await, b"first question");
    }

    /// As `wsl.exe` with `docker system dial-stdio` behind it.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_is_a_connection_too() {
        let shell = |then: &str| {
            let mut command = Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(format!("while IFS= read -r line && [ \"$line\" != \"$(printf '\\r')\" ]; do :; done; {then}"));
            Box::new(Child::start(command).unwrap())
        };
        let request = |path: &str| Request::get(path).body(body_full(Vec::new().into())).unwrap();
        let answer =
            send(shell("printf 'HTTP/1.1 200 OK\\r\\nContent-Length: 2\\r\\n\\r\\n[]'"), request("/info")).await;
        assert_eq!(whole(answer.unwrap()).await.unwrap(), b"[]");

        // `cat` ends only when its input is closed.
        let echo =
            "printf 'HTTP/1.1 101 UPGRADED\\r\\nConnection: Upgrade\\r\\nUpgrade: tcp\\r\\n\\r\\n'; cat; printf '!'";
        let answer = send(shell(echo), request("/v1.44/containers/a/attach")).await.unwrap();
        assert_eq!(talk(TokioIo::new(hyper::upgrade::on(answer).await.unwrap())).await, b"question!");

        // It says nothing for as long as it runs, and a drop ends it.
        let mut child = shell("sleep 60");
        let id = child._process.id().unwrap() as i32;
        let mut silence = [0];
        assert!(timeout(Duration::from_millis(50), child.read(&mut silence)).await.is_err());
        drop(child);
        // SAFETY: signal 0 only asks whether the process is there.
        let gone = async {
            while unsafe { libc::kill(id, 0) } == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await
            }
        };
        timeout(SOON, gone).await.expect("the child outlived its connection");
    }

    /// Requirement 15.7. The words of `docker` are those of its version 29; those
    /// of `wsl.exe` are from its source and its messages.
    #[test]
    fn why_there_is_no_answer_from_a_distribution() {
        let raw = "failed to open the raw stream connection: dial unix /var/run/docker.sock: connect: ";
        let dialed = |words: &str| format!("{raw}{words}\n");
        let wsl = |code: &str| {
            let text = format!("Die angeforderte Aktion ist fehlgeschlagen.\r\nFehlercode: {code}\r\n");
            text.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>()
        };
        let missing = "<3>WSL (9) ERROR: CreateProcessCommon:640: execvpe(docker) failed: No such file or directory\n";
        for (output, errors, kind, words) in [
            (vec![], missing.to_owned(), io::ErrorKind::NotFound, "no docker command"),
            // Docker Desktop has such a command for every distribution.
            (
                b"\nThe command 'docker' could not be found in this WSL 2 distro.\n".to_vec(),
                String::new(),
                io::ErrorKind::NotFound,
                "no docker command",
            ),
            (vec![], dialed("permission denied"), io::ErrorKind::PermissionDenied, "group docker"),
            (vec![], dialed("no such file or directory"), NOT_ON, "not on"),
            (vec![], dialed("connection refused"), NOT_ON, "not on"),
            (vec![], format!("wsl: a warning\n{}", dialed("connection refused")), NOT_ON, "not on"),
            (wsl("Wsl/Service/WSL_E_DISTRO_NOT_FOUND"), String::new(), io::ErrorKind::NotFound, "no distribution"),
            (
                wsl("Wsl/Service/CreateInstance/MountVhd/ERROR_FILE_NOT_FOUND"),
                String::new(),
                io::ErrorKind::Other,
                "does not start: Die angeforderte",
            ),
        ] {
            let error = Error::from(no_answer(&output, errors.as_bytes()));
            let why = unreached(&error).unwrap_or_else(|| panic!("{errors} {error:?}"));
            assert_eq!(why.0.kind(), kind, "{why}");
            assert!(why.to_string().contains(words), "{why}");
        }
        // The request may have been carried out.
        for (output, errors) in [
            (vec![], "write unix @->/var/run/docker.sock: write: broken pipe\u{7}\n".to_owned()),
            (wsl("Wsl/Service/E_UNEXPECTED"), String::new()),
            (vec![], String::new()),
        ] {
            let error = Error::from(no_answer(&output, errors.as_bytes()));
            assert!(unreached(&error).is_none(), "{error:?}");
            let words = said(&error).unwrap_or_default();
            assert!(!words.contains(char::is_control) && words.is_empty() == (output.is_empty() && errors.is_empty()));
        }
    }

    /// Whether it still takes the request or is gone before, and also where
    /// `wsl.exe` says it on standard output.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_child_without_an_answer_says_why() {
        let ask = async |script: &str| {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            let child = Box::new(Child::start(command).unwrap());
            // More than a pipe holds.
            let request = Request::post("/info").body(body_full(vec![b' '; 1 << 20].into())).unwrap();
            timeout(SOON, send(child, request)).await.expect("in time").unwrap_err()
        };
        let refused = "echo 'dial unix /a: connect: connection refused' >&2";
        for script in [
            refused.to_owned(),
            format!("read -r line; {refused}"),
            format!("sleep 0.2; {refused}"),
            "echo Wsl/Service/WSL_E_DISTRO_NOT_FOUND".into(),
            format!("head -c 200000 /dev/zero | tr '\\0' x; {refused}"),
        ] {
            let error = ask(&script).await;
            assert!(unreached(&error).is_some(), "{script}: {error:?}");
        }
        let error = ask("echo 'it broke' >&2").await;
        assert!(unreached(&error).is_none(), "{error:?}");
        assert_eq!(said(&error), Some("it broke"));
    }

    /// The first bytes decide, and none of them is lost.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_answer_of_a_child_can_come_in_any_pieces() {
        let script = "printf HT; sleep 0.1; printf 'TP/1.1 200 OK\\r\\nContent-Le'; sleep 0.1; printf 'ngth: 2\\r\\n\\r\\n[]'; \
                      head -c 200000 /dev/zero >&2 && printf '{}'";
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        let mut child = Child::start(command).unwrap();
        let mut answer = Vec::new();
        let mut byte = [0];
        while timeout(SOON, child.read(&mut byte)).await.expect("in time").unwrap() == 1 {
            answer.push(byte[0]);
        }
        assert_eq!(answer, b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]{}");
    }

    #[test]
    fn a_distribution_is_asked_for_the_recorded_socket() {
        let command = wsl("Ubuntu 24.04", "/run/user/1000/docker.sock");
        let arguments: Vec<_> = command.as_std().get_args().map(|argument| argument.to_str().unwrap()).collect();
        assert_eq!(command.as_std().get_program(), "wsl.exe");
        assert_eq!(
            arguments,
            [
                "--distribution",
                "Ubuntu 24.04",
                "--exec",
                "docker",
                "--host",
                "unix:///run/user/1000/docker.sock",
                "system",
                "dial-stdio"
            ]
        );
    }

    /// Before the head of the answer, in the middle of its body, and as a
    /// stream: the engine hears of the end of each.
    #[tokio::test]
    async fn a_drop_closes_the_connection() {
        let (told, mut events) = mpsc::unbounded_channel();
        let reach = serve(move |asked, mut stream| {
            let told = told.clone();
            async move {
                if asked.head.contains("/wait") {
                    stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
                } else if asked.head.contains("/attach") {
                    stream.write_all(HTTP_101.as_bytes()).await.unwrap();
                }
                told.send("asked").unwrap();
                let _ = stream.read(&mut [0]).await;
                told.send("closed").unwrap();
            }
        })
        .await;
        let docker = client(&reach).unwrap();
        let mut next = async |what| assert_eq!(timeout(SOON, events.recv()).await.expect(what), Some(what));

        let call = tokio::spawn({
            let docker = docker.clone();
            async move { docker.list_networks(None).await.map(drop) }
        });
        next("asked").await;
        call.abort();
        next("closed").await;

        let call = tokio::spawn({
            let docker = docker.clone();
            async move {
                use futures_util::StreamExt;
                pin!(docker.wait_container("a", None::<bollard::query_parameters::WaitContainerOptions>))
                    .next()
                    .await
                    .is_some()
            }
        });
        next("asked").await;
        // The head has to arrive, so that it is the body that is dropped.
        tokio::time::sleep(Duration::from_millis(200)).await;
        call.abort();
        next("closed").await;

        let stream = switch(&reach, "/v1.44/containers/a/attach").await.unwrap();
        next("asked").await;
        drop(stream);
        next("closed").await;
    }
}
