//! One connection to an engine for each request, below bollard: a Unix socket,
//! a named pipe, a child (`wsl.exe`), or TCP for the fake engine. Counts the
//! bytes of an answer; knows nothing of what they say.
use super::engine::Reach;
use bollard::Docker;

/// The most bytes of one answer, `policy::engine::ANSWER_MAX`. Not for
/// `attach`, `wait` and `archive`.
pub const ANSWER_MAX: usize = 1 << 20;
/// What `Fault::Unreached` is made of: no connection. Any other I/O error came
/// after the request may have been sent, and is `Fault::Unknown`.
#[derive(Debug)]
pub struct NoConnection(pub std::io::Error);
impl std::fmt::Display for NoConnection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}
impl std::error::Error for NoConnection {}
/// API 1.44, origin-form requests, `Host: docker`, HTTP/1.1 with upgrades.
/// Shutdown ends the standard input of a child; a drop kills it.
pub fn client(_reach: &Reach) -> Result<Docker, bollard::errors::Error> {
    todo!()
}
/// The `NoConnection` in an error of bollard.
pub fn unreached(_error: &bollard::errors::Error) -> Option<&NoConnection> {
    todo!()
}
/// A GET whose whole answer is given as bytes (`/info`, `/version`).
pub async fn raw(_reach: &Reach, _path: &str) -> std::io::Result<(u16, Vec<u8>)> {
    todo!()
}
