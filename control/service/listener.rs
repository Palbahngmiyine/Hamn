//! The address of a service: who waits there, without taking what it cannot
//! serve. On Unix a connection that waits stays in the queue of the socket,
//! where the next run finds it when this one is replaced: looking is `poll` on
//! the descriptor, and only `Accept` accepts. A channel and Windows have no
//! such look; there one is taken and held, and the listener outlives the run.
use super::{
    conn::{Conn, Stream},
    policy::{Listen, Listening},
};
use std::io;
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
}
impl Listener {
    /// The sockets of systemd (LISTEN_PID, LISTEN_FDS), told apart by family and
    /// `getsockname`, since one socket unit gives them one name; checked to be
    /// what the definition says.
    #[cfg(unix)]
    pub fn inherited(_listen: Option<Listen>) -> io::Result<Self> {
        todo!()
    }
    /// The resident process. Windows: SO_EXCLUSIVEADDRUSE. Backlog 4096.
    pub fn bind(_listen: Option<Listen>, _mesh: mpsc::Receiver<Box<dyn Stream>>) -> io::Result<Self> {
        todo!()
    }
    /// What the machine asks for: `Accept` gives the next one (a held one
    /// first), `Watch` answers `None` when one waits, `Leave` never ends. An error of accept (no descriptor left) is tried again after
    /// 100 ms. Safe to drop.
    pub async fn next(&mut self, _listen: Listening) -> Option<Incoming> {
        todo!()
    }
    /// Now, without waiting: asks the kernel, not tokio's memory of it.
    pub fn has_waiting(&mut self) -> bool {
        todo!()
    }
}
