//! The address of a service: who waits there, without taking what it cannot
//! serve. On Unix a connection that waits stays in the queue of the socket,
//! where the next run finds it when this one is replaced: looking is `poll` on
//! the descriptor, and only `Accept` accepts. A channel and Windows have no
//! such look; there one is taken and held, and the listener outlives the run.
use super::{
    conn::{Conn, Stream},
    policy::{Listen, Listening},
};
use std::{io, net::SocketAddr, time::Duration};
#[cfg(unix)]
use tokio::io::unix::AsyncFd;
use tokio::sync::mpsc;

pub enum Incoming {
    Client(Conn),
    Service(Box<dyn Stream>),
}
/// The listeners of tokio have no public look, hence `AsyncFd`.
#[cfg(unix)]
type Tcp = AsyncFd<std::net::TcpListener>;
#[cfg(windows)]
type Tcp = tokio::net::TcpListener;
pub enum Mesh {
    #[cfg(unix)]
    Socket(AsyncFd<std::os::unix::net::UnixListener>),
    Channel(mpsc::Receiver<Box<dyn Stream>>),
}
/// `held`: only from a channel, and from the address on Windows.
pub struct Listener {
    client: Option<Tcp>,
    mesh: Mesh,
    held: Option<Incoming>,
    /// Whose turn it is when both have one, so that neither starves.
    mesh_first: bool,
}

const BACKLOG: u32 = 4096;
/// Without a descriptor an accept fails at once, again and again.
const AGAIN: Duration = Duration::from_millis(100);

fn address(listen: Listen) -> SocketAddr {
    let ip = if listen.ipv6 { std::net::Ipv6Addr::LOCALHOST.into() } else { std::net::Ipv4Addr::LOCALHOST.into() };
    SocketAddr::new(ip, listen.port)
}

impl Listener {
    /// The sockets of systemd (LISTEN_PID, LISTEN_FDS), told apart by family and
    /// `getsockname`, since one socket unit gives them one name. Once in a
    /// process, before it starts another.
    #[cfg(unix)]
    pub fn inherited() -> io::Result<Self> {
        let number = |name| std::env::var(name).ok().and_then(|text| text.parse::<u32>().ok());
        if number("LISTEN_PID") != Some(std::process::id()) {
            return Err(io::Error::other("systemd gave this process no sockets"));
        }
        let count = number("LISTEN_FDS").filter(|count| *count <= 16).unwrap_or(0) as i32;
        // SAFETY: LISTEN_PID says that they were opened for this process, and
        // nothing has taken them yet.
        let sockets = (3..3 + count).map(|fd| unsafe { std::os::fd::FromRawFd::from_raw_fd(fd) }).collect();
        Self::from_sockets(sockets)
    }
    #[cfg(unix)]
    fn from_sockets(sockets: Vec<std::os::fd::OwnedFd>) -> io::Result<Self> {
        let (mut client, mut mesh) = (None, None);
        for socket in sockets {
            let family = unix::listening(&socket)?;
            // SAFETY: an open descriptor, which stays open.
            unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&socket), libc::F_SETFD, libc::FD_CLOEXEC) };
            let twice = if family == libc::AF_UNIX {
                mesh.replace(std::os::unix::net::UnixListener::from(socket)).is_some()
            } else {
                client.replace(std::net::TcpListener::from(socket)).is_some()
            };
            if twice {
                return Err(io::Error::other("systemd gave two sockets of one kind"));
            }
        }
        let mesh = mesh.ok_or_else(|| io::Error::other("systemd gave no socket for other services"))?;
        mesh.set_nonblocking(true)?;
        Ok(Self {
            client: client.map(unix::watched).transpose()?,
            mesh: Mesh::Socket(AsyncFd::new(mesh)?),
            held: None,
            mesh_first: false,
        })
    }
    /// Whether the address that systemd gave is the one of the definition.
    #[cfg(unix)]
    pub fn is_for(&self, listen: Option<Listen>) -> io::Result<()> {
        let given = self.client.as_ref().map(|client| client.get_ref().local_addr()).transpose()?;
        if given == listen.map(address) {
            return Ok(());
        }
        let name = |address: Option<SocketAddr>| address.map_or("none".into(), |address| address.to_string());
        let (given, asked) = (name(given), name(listen.map(address)));
        Err(io::Error::other(format!("the address of systemd is {given}, that of the service {asked}")))
    }
    /// The resident process. Windows: SO_EXCLUSIVEADDRUSE. Backlog 4096.
    pub fn bind(listen: Option<Listen>, mesh: mpsc::Receiver<Box<dyn Stream>>) -> io::Result<Self> {
        let bound = |listen| {
            let address = address(listen);
            let socket =
                if address.is_ipv6() { tokio::net::TcpSocket::new_v6()? } else { tokio::net::TcpSocket::new_v4()? };
            // On Unix: connections that ended a moment ago are in nobody's way.
            // On Windows it would let another process take the address.
            #[cfg(unix)]
            socket.set_reuseaddr(true)?;
            // Without it another process takes the address with SO_REUSEADDR, as
            // the relay of WSL for what listens in a distribution.
            #[cfg(windows)]
            exclusive(&socket)?;
            socket.bind(address)?;
            let listener = socket.listen(BACKLOG)?;
            #[cfg(unix)]
            let listener = unix::watched(listener.into_std()?)?;
            io::Result::Ok(listener)
        };
        Ok(Self { client: listen.map(bound).transpose()?, mesh: Mesh::Channel(mesh), held: None, mesh_first: false })
    }

    /// What the machine asks for: `Accept` gives the next one (a held one
    /// first), `Watch` answers `None` when one waits, `Leave` never ends. An
    /// error of accept (no descriptor left) is tried again after 100 ms. Safe to
    /// drop.
    pub async fn next(&mut self, listen: Listening) -> Option<Incoming> {
        match listen {
            Listening::Leave => std::future::pending().await,
            Listening::Watch => {
                if self.held.is_none() {
                    self.held = self.arrival(false).await;
                }
                None
            }
            Listening::Accept => match self.held.take() {
                Some(held) => Some(held),
                None => self.arrival(true).await,
            },
        }
    }
    /// Without `take` only what cannot be looked at is taken.
    async fn arrival(&mut self, take: bool) -> Option<Incoming> {
        self.mesh_first = !self.mesh_first;
        let client = async {
            match &self.client {
                Some(client) => next_client(client, take).await,
                None => std::future::pending().await,
            }
        };
        let service = async {
            match &mut self.mesh {
                #[cfg(unix)]
                Mesh::Socket(socket) => {
                    let accept = |socket: &std::os::unix::net::UnixListener| {
                        let (stream, _) = socket.accept()?;
                        stream.set_nonblocking(true)?;
                        tokio::net::UnixStream::from_std(stream)
                    };
                    let stream = unix::next(socket, take, accept).await;
                    stream.map(|stream| Incoming::Service(Box::new(stream)))
                }
                Mesh::Channel(queue) => match queue.recv().await {
                    Some(stream) => Some(Incoming::Service(stream)),
                    // Nobody can reach the service any more.
                    None => std::future::pending().await,
                },
            }
        };
        if self.mesh_first {
            tokio::select! { biased; next = service => next, next = client => next }
        } else {
            tokio::select! { biased; next = client => next, next = service => next }
        }
    }
    /// Now, without waiting: asks the kernel, not tokio's memory of it. On Windows
    /// it has only that: one that it misses waits in the queue for the next run.
    pub fn has_waiting(&mut self) -> bool {
        if self.held.is_some() {
            return true;
        }
        #[cfg(unix)]
        if self.client.as_ref().is_some_and(|client| unix::waits(client.get_ref())) {
            return true;
        }
        #[cfg(windows)]
        if let Some(client) = &self.client {
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            while let std::task::Poll::Ready(Ok((stream, _))) = client.poll_accept(&mut context) {
                // One that has gone already is not the last that waits.
                if let Ok(conn) = Conn::client(stream) {
                    self.held = Some(Incoming::Client(conn));
                    return true;
                }
            }
        }
        match &mut self.mesh {
            #[cfg(unix)]
            Mesh::Socket(socket) => unix::waits(socket.get_ref()),
            Mesh::Channel(queue) => {
                self.held = queue.try_recv().ok().map(Incoming::Service);
                self.held.is_some()
            }
        }
    }
}

#[cfg(windows)]
fn exclusive(socket: &tokio::net::TcpSocket) -> io::Result<()> {
    use windows_sys::Win32::Networking::WinSock::{SO_EXCLUSIVEADDRUSE, SOL_SOCKET, setsockopt};
    let socket = std::os::windows::io::AsRawSocket::as_raw_socket(socket) as usize;
    let on = 1i32;
    // SAFETY: an open socket, and `on` has the size that is given.
    let status = unsafe {
        setsockopt(socket, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, (&raw const on).cast(), size_of_val(&on) as i32)
    };
    if status == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

#[cfg(unix)]
async fn next_client(client: &Tcp, take: bool) -> Option<Incoming> {
    let accept = |client: &std::net::TcpListener| {
        let (stream, _) = client.accept()?;
        stream.set_nonblocking(true)?;
        tokio::net::TcpStream::from_std(stream).and_then(Conn::client)
    };
    unix::next(client, take, accept).await.map(Incoming::Client)
}
#[cfg(windows)]
async fn next_client(client: &Tcp, _take: bool) -> Option<Incoming> {
    loop {
        match client.accept().await {
            // An error here is one of this connection, which is gone.
            Ok((stream, _)) => {
                if let Ok(conn) = Conn::client(stream) {
                    return Some(Incoming::Client(conn));
                }
            }
            Err(error) => failed(&error).await,
        }
    }
}
/// After an accept that gave nothing.
async fn failed(error: &io::Error) {
    // The client went away before it was accepted; the next may be there.
    if !matches!(error.kind(), io::ErrorKind::ConnectionAborted | io::ErrorKind::Interrupted) {
        eprintln!("hamn: cannot accept a connection: {error}");
        tokio::time::sleep(AGAIN).await;
    }
}

#[cfg(unix)]
mod unix {
    use super::*;
    use std::os::fd::{AsRawFd, OwnedFd};

    pub fn watched(listener: std::net::TcpListener) -> io::Result<Tcp> {
        listener.set_nonblocking(true)?;
        AsyncFd::new(listener)
    }
    pub fn waits(socket: &impl AsRawFd) -> bool {
        let mut look = libc::pollfd { fd: socket.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: one entry, and no wait.
        unsafe { libc::poll(&mut look, 1, 0) > 0 }
    }
    /// `None` without `take`, once one waits.
    pub async fn next<L: AsRawFd, T>(
        socket: &AsyncFd<L>,
        take: bool,
        accept: impl Fn(&L) -> io::Result<T>,
    ) -> Option<T> {
        loop {
            // The readiness is forgotten only when the kernel says that nobody
            // waits: it is told once for all that came together.
            let Ok(mut ready) = socket.readable().await else { return std::future::pending().await };
            if !waits(socket.get_ref()) {
                ready.clear_ready();
                continue;
            }
            if !take {
                return None;
            }
            match accept(socket.get_ref()) {
                Ok(accepted) => return Some(accepted),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => ready.clear_ready(),
                Err(error) => failed(&error).await,
            }
        }
    }
    /// The family of a stream socket that listens.
    pub fn listening(socket: &OwnedFd) -> io::Result<libc::c_int> {
        let option = |name| {
            let mut value: libc::c_int = 0;
            let mut length = size_of_val(&value) as libc::socklen_t;
            // SAFETY: an int of the length that is passed.
            let status = unsafe {
                libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, name, (&raw mut value).cast(), &mut length)
            };
            if status == 0 { Ok(value) } else { Err(io::Error::last_os_error()) }
        };
        // SAFETY: zeros are a valid address, and `length` is its size.
        let family = unsafe {
            let mut address: libc::sockaddr_storage = std::mem::zeroed();
            let mut length = size_of_val(&address) as libc::socklen_t;
            if libc::getsockname(socket.as_raw_fd(), (&raw mut address).cast(), &mut length) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::c_int::from(address.ss_family)
        };
        let known = [libc::AF_UNIX, libc::AF_INET, libc::AF_INET6].contains(&family);
        // macOS, which only runs the tests, does not tell whether one listens.
        let listens = !cfg!(target_os = "linux") || option(libc::SO_ACCEPTCONN)? != 0;
        if !known || option(libc::SO_TYPE)? != libc::SOCK_STREAM || !listens {
            return Err(io::Error::other("systemd gave a socket that takes no connections"));
        }
        Ok(family)
    }
}

#[cfg(test)]
#[path = "listener_tests.rs"]
mod tests;
