//! One connection of a client or of another service: bytes, an end for each
//! direction, and a reset that the other side can tell from an end.
//!
//! Whatever is dropped before its end was sent is reset, so that nobody takes a
//! cut stream for a whole one.
use super::{
    mux::{DATA_MAX, HEADER, Refusal},
    spec::Protocol,
};
use std::{
    future::poll_fn,
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::{
        TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::Semaphore,
    time::timeout,
};

pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// `Link`: after the lines of `mesh`, DATA and END of PROTOCOL.md with number 1,
/// because a Unix socket, a pipe and a channel know no reset. There a stream
/// that is over before END was reset.
pub enum Conn {
    /// From [`Conn::client`].
    Tcp(TcpStream),
    Link(Box<dyn Stream>),
}

/// Failure answers at the same time in this process, as each has a descriptor
/// for some seconds. One more client is reset.
static ANSWERS: Semaphore = Semaphore::const_new(128);
const FIRST_BYTES: Duration = Duration::from_secs(5);
/// What a client may still send after a failure answer, and for how long.
const DRAIN: Duration = Duration::from_secs(5);
const DRAIN_BYTES: usize = 64 << 20;
/// Where the system tells of an end only when it is asked.
const LOOK_AGAIN: Duration = Duration::from_millis(200);

const DATA: u8 = 1;
const END: u8 = 3;

impl Conn {
    /// From now on closing it resets it, until its end was sent.
    pub fn client(stream: TcpStream) -> io::Result<Self> {
        stream.set_zero_linger()?;
        // The other end has put the bytes together already.
        stream.set_nodelay(true)?;
        Ok(Self::Tcp(stream))
    }
    pub fn split(self) -> (Reading, Writing) {
        let (source, sink) = match self {
            Self::Tcp(stream) => {
                let (read, write) = stream.into_split();
                (Source::Tcp(read), Sink::Tcp(write))
            }
            Self::Link(stream) => {
                let link = Link(Arc::new(Mutex::new((stream, false))));
                (
                    Source::Link { stream: link.clone(), header: [0; HEADER], have: 0, left: 0, ended: false },
                    Sink::Link(link),
                )
            }
        };
        (Reading(source), Writing { sink: Some(sink), ended: false })
    }
    /// Ends when a client has reset the connection. For one that is not read
    /// yet; an end without a reset is not told. Safe to drop.
    pub async fn gone(&mut self) {
        match self {
            Self::Tcp(stream) => reset_of(stream).await,
            Self::Link(_) => std::future::pending().await,
        }
    }
    /// The failure answer of a client: 503 with the word for HTTP, after its
    /// first bytes, since before them it might be taken for the answer to
    /// nothing; one that sends nothing for 5 s gets nothing. TCP is reset. Ends
    /// by itself within 10 s.
    pub async fn refuse(self, protocol: Protocol, why: Refusal, retry_after_ms: u64) {
        if let (Self::Tcp(stream), Protocol::Http, Ok(_place)) = (self, protocol, ANSWERS.try_acquire()) {
            answer(stream, &unavailable(why, retry_after_ms), FIRST_BYTES, DRAIN).await;
        }
    }
}

/// Only the kind of reason: how much memory there is, is not for a client.
fn unavailable(why: Refusal, retry_after_ms: u64) -> String {
    let word = why.word();
    format!(
        "HTTP/1.1 503 Service Unavailable\r\n\
         Content-Type: text/plain; charset=utf-8\r\n\
         Content-Length: {}\r\n\
         Retry-After: {}\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\
         \r\n\
         {word}\n",
        word.len() + 1,
        retry_after_ms.div_ceil(1000).max(1)
    )
}
async fn answer(mut stream: TcpStream, text: &str, first: Duration, drain: Duration) {
    let mut buffer = vec![0; 16384];
    if !matches!(timeout(first, stream.read(&mut buffer)).await, Ok(Ok(count)) if count > 0) {
        return;
    }
    let said = async {
        stream.write_all(text.as_bytes()).await?;
        stream.shutdown().await?;
        // Closing with unread input would reset the connection, and a client
        // that still sends might lose the answer.
        let mut left = DRAIN_BYTES;
        while left > 0 {
            match stream.read(&mut buffer).await? {
                0 => break,
                count => left = left.saturating_sub(count),
            }
        }
        io::Result::Ok(())
    };
    let _ = timeout(drain, said).await;
    end_in_order(&stream);
}

/// Closing it sends what is left and does not reset it any more.
fn end_in_order(stream: &TcpStream) {
    #[expect(deprecated, reason = "it blocks only for a time above 0, and nothing else takes a zero linger back")]
    let _ = stream.set_linger(None);
}
/// Windows reports a reset as the end of both directions and not as an error,
/// and nothing at all while input waits; but there a reset drops that input, so
/// that a look at it fails. A client on Windows that closes after its end sends
/// no reset, whatever its linger: only what is written to it then fails.
#[cfg(windows)]
async fn reset_of(stream: &TcpStream) {
    while stream.peek(&mut [0]).await.is_ok() {
        tokio::time::sleep(LOOK_AGAIN).await;
    }
}
#[cfg(not(windows))]
async fn reset_of(stream: &TcpStream) {
    if stream.ready(tokio::io::Interest::ERROR).await.is_err() {
        std::future::pending().await
    }
}
fn was_reset() -> io::Error {
    io::ErrorKind::ConnectionReset.into()
}

/// A `Conn::Link` in two halves, which one task uses: each direction has one
/// waker. With whether our end was sent.
#[derive(Clone)]
struct Link(Arc<Mutex<(Box<dyn Stream>, bool)>>);
impl Link {
    fn lock(&self) -> MutexGuard<'_, (Box<dyn Stream>, bool)> {
        self.0.lock().unwrap()
    }
    /// Ends when nobody has the other side any more, as far as that is an abort:
    /// after our end the peer closes in good order, and what it has sent, with
    /// its own end, may not be read yet. Reads nothing, sends nothing.
    async fn aborted(&self) {
        let looks = async {
            loop {
                let written = poll_fn(|context| {
                    let (stream, _) = &mut *self.lock();
                    Pin::new(stream).poll_write(context, &[])
                });
                if written.await.is_err() {
                    return;
                }
                tokio::time::sleep(LOOK_AGAIN).await;
            }
        };
        looks.await;
        if self.lock().1 {
            std::future::pending().await
        }
    }
}
impl AsyncRead for Link {
    fn poll_read(self: Pin<&mut Self>, context: &mut Context<'_>, buffer: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.lock().0).poll_read(context, buffer)
    }
}
impl AsyncWrite for Link {
    fn poll_write(self: Pin<&mut Self>, context: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.lock().0).poll_write(context, bytes)
    }
    fn poll_flush(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.lock().0).poll_flush(context)
    }
    fn poll_shutdown(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.lock().0).poll_shutdown(context)
    }
}

pub struct Reading(Source);
enum Source {
    Tcp(OwnedReadHalf),
    Link {
        stream: Link,
        /// Of a frame, the first `have` bytes; and what is `left` of its DATA.
        header: [u8; HEADER],
        have: usize,
        left: usize,
        ended: bool,
    },
}
impl Reading {
    /// 0: the peer ended. `Err`: it reset. Safe to drop.
    pub async fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let (stream, header, have, left, ended) = match &mut self.0 {
            Source::Tcp(stream) => return stream.read(buffer).await,
            Source::Link { stream, header, have, left, ended } => (stream, header, have, left, ended),
        };
        while !*ended {
            if *left > 0 {
                let most = buffer.len().min(*left);
                let count = stream.read(&mut buffer[..most]).await?;
                *left -= count;
                return if count > 0 { Ok(count) } else { Err(was_reset()) };
            }
            match stream.read(&mut header[*have..]).await? {
                0 => return Err(was_reset()),
                count => *have += count,
            }
            if *have < HEADER {
                continue;
            }
            *have = 0;
            let length = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
            match (header[0], length, &header[4..]) {
                (DATA, 1..=DATA_MAX, [0, 0, 0, 1]) => *left = length,
                (END, 0, [0, 0, 0, 1]) => *ended = true,
                _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "another service sent no frame")),
            }
        }
        Ok(0)
    }
    /// Ends when the peer has given the connection up, as far as that can be told
    /// without reading: a TCP client that has reset it, or another service that
    /// closed before our end. Safe to drop.
    pub async fn gone(&mut self) {
        match &mut self.0 {
            Source::Tcp(stream) => reset_of(stream.as_ref()).await,
            Source::Link { stream, ended: true, .. } => drop(stream.read(&mut [0]).await),
            Source::Link { stream, .. } => stream.aborted().await,
        }
    }
}

/// Dropped before `end`: a reset. The peer hears of it when the `Reading` is
/// dropped too, because the two are one socket.
pub struct Writing {
    /// Always there until `drop`.
    sink: Option<Sink>,
    ended: bool,
}
enum Sink {
    Tcp(OwnedWriteHalf),
    Link(Link),
}
impl Writing {
    /// All or an error. Not safe to drop: reset afterwards.
    pub async fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self.sink() {
            Sink::Tcp(stream) => stream.write_all(bytes).await,
            Sink::Link(stream) => {
                for bytes in bytes.chunks(DATA_MAX) {
                    stream.write_all(&header(DATA, bytes.len())).await?;
                    stream.write_all(bytes).await?;
                }
                stream.flush().await
            }
        }
    }
    pub async fn end(&mut self) -> io::Result<()> {
        match self.sink() {
            Sink::Tcp(stream) => stream.shutdown().await?,
            Sink::Link(stream) => {
                // Before the peer can know it, and go.
                stream.lock().1 = true;
                stream.write_all(&header(END, 0)).await?;
                stream.flush().await?;
            }
        }
        self.ended = true;
        Ok(())
    }
    /// Until the peer's system has everything that was written: what comes from
    /// the peer afterwards, or a reset by us, does not take it back. Or until the
    /// peer has reset the connection. Where the system does not tell, it ends at
    /// once. Safe to drop.
    pub async fn arrived(&mut self) {
        if let Some(Sink::Tcp(stream)) = &self.sink {
            let arrives = async {
                while unsent(stream.as_ref()) > 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::select! { () = arrives => {}, () = reset_of(stream.as_ref()) => {} }
        }
    }
    /// Drops what was not sent; the peer sees an error, not an end. After `end`
    /// Windows resets nothing: there the peer sees the error when it next sends.
    pub fn reset(mut self) {
        self.ended = false;
    }
    fn sink(&mut self) -> &mut Sink {
        self.sink.as_mut().expect("there until drop")
    }
}
impl Drop for Writing {
    fn drop(&mut self) {
        if let Some(Sink::Tcp(stream)) = self.sink.take() {
            if self.ended {
                end_in_order(stream.as_ref());
            } else {
                // A drop of tokio's half would send an end first.
                stream.forget();
            }
        }
    }
}
fn header(kind: u8, length: usize) -> [u8; HEADER] {
    let [_, high, middle, low] = (length as u32).to_be_bytes();
    [kind, high, middle, low, 0, 0, 0, 1]
}

/// Bytes that the peer's system has not confirmed.
#[cfg(unix)]
fn unsent(stream: &TcpStream) -> i32 {
    use std::os::fd::AsRawFd;
    let mut count: libc::c_int = 0;
    #[cfg(target_os = "linux")]
    // SAFETY: an open socket, and an int for the answer.
    let result = unsafe { libc::ioctl(stream.as_raw_fd(), libc::TIOCOUTQ, &mut count) };
    #[cfg(not(target_os = "linux"))]
    // SAFETY: an open socket, and an int of the length that is passed.
    let result = unsafe {
        let mut length = size_of_val(&count) as libc::socklen_t;
        libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_NWRITE, (&raw mut count).cast(), &mut length)
    };
    if result == 0 { count } else { 0 }
}
#[cfg(not(unix))]
fn unsent(_: &TcpStream) -> i32 {
    0
}

#[cfg(test)]
#[path = "conn_tests.rs"]
mod tests;
