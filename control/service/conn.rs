//! One connection of a client or of another service: bytes, an end for each
//! direction, and a reset that the other side can tell from an end.
use super::{mux::Refusal, spec::Protocol};
use std::io;
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};

pub trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// `Link`: after the lines of `mesh`, DATA, END and RESET of PROTOCOL.md with
/// number 1, because a Unix socket, a pipe and a channel know no reset.
pub enum Conn {
    Tcp(TcpStream),
    Link(Box<dyn Stream>),
}
pub struct Reading {
    _private: (),
}
pub struct Writing {
    _private: (),
}
impl Conn {
    pub fn split(self) -> (Reading, Writing) {
        todo!()
    }
    /// The failure answer of a client: 503 with the word for HTTP, after its
    /// first bytes or 5 s; TCP is reset. Ends by itself within 10 s.
    pub async fn refuse(self, _protocol: Protocol, _why: Refusal, _retry_after_ms: u64) {
        todo!()
    }
}
impl Reading {
    /// 0: the peer ended. `Err`: it reset. Safe to drop.
    pub async fn read(&mut self, _buffer: &mut [u8]) -> io::Result<usize> {
        todo!()
    }
}
impl Writing {
    /// All or an error. Not safe to drop: reset afterwards.
    pub async fn write(&mut self, _bytes: &[u8]) -> io::Result<()> {
        todo!()
    }
    pub async fn end(&mut self) -> io::Result<()> {
        todo!()
    }
    /// Drops what was not sent; the peer sees an error, not an end.
    pub fn reset(self) {
        todo!()
    }
}
