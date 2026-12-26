//! Connections between services (design 5.6, 17.4): who may open one, and how
//! the caller reaches the target. The lines are those of macOS:
//! `{"from":"web"}`, `{"ok":true}`, `{"ok":false,"reason":"busy"}`.
use super::{
    conn::{Conn, Stream},
    mux::Refusal,
    store::Store,
};
use std::{
    collections::HashMap,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc,
    time::{sleep, timeout},
};

/// By name: the queue of the listener of each open service.
pub type Queues = HashMap<String, mpsc::Sender<Box<dyn Stream>>>;

/// Before the newline.
const LINE_MAX: usize = 512;
const LINE: Duration = Duration::from_secs(5);
/// Ten wakes, one after the other. A target that fails says so earlier.
const ANSWER: Duration = Duration::from_secs(20 * 60);
const FULL: Duration = Duration::from_secs(5);
const FULL_AGAIN: Duration = Duration::from_millis(50);
/// Of a channel between two services, for each direction.
const CHANNEL_BYTES: usize = 65536;

/// How a target is reached. A target that sleeps wakes by it.
#[derive(Clone)]
pub enum Mesh {
    /// `mesh.sock` of the target's directory, which systemd holds.
    Sockets(Arc<Store>),
    /// The resident process: a channel to the listener of each open service.
    Channels(Arc<Store>, Arc<Mutex<Queues>>),
}
impl Mesh {
    /// Whose definitions say who may connect.
    pub fn store(&self) -> &Store {
        match self {
            Self::Sockets(store) | Self::Channels(store, _) => store,
        }
    }
    /// Until the target answers: at most 20 min of awake time, since it may
    /// wait for a target of its own. `Stopped`: nobody listens. A full queue is
    /// tried again for 5 s, then `Busy`. Dropping it frees the target.
    pub async fn dial(&self, from: &str, target: &str) -> Result<Conn, Refusal> {
        let answered = async {
            let mut stream = self.reach(target).await?;
            let asked = async {
                stream.write_all(format!("{{\"from\":\"{from}\"}}\n").as_bytes()).await?;
                stream.flush().await?;
                read_line(&mut stream).await
            };
            let line = asked.await.map_err(|_| Refusal::Failed)?;
            if line == r#"{"ok":true}"# {
                return Ok(Conn::Link(stream));
            }
            let word = line.strip_prefix(r#"{"ok":false,"reason":""#).and_then(|line| line.strip_suffix(r#""}"#));
            Err(word.and_then(Refusal::from_word).unwrap_or(Refusal::Failed))
        };
        timeout(ANSWER, answered).await.unwrap_or(Err(Refusal::Failed))
    }
    async fn reach(&self, target: &str) -> Result<Box<dyn Stream>, Refusal> {
        let again = async {
            loop {
                match self.try_reach(target).await {
                    Err(Refusal::Busy) => sleep(FULL_AGAIN).await,
                    reached => return reached,
                }
            }
        };
        timeout(FULL, again).await.unwrap_or(Err(Refusal::Busy))
    }
    /// `Busy`: its queue is full now.
    async fn try_reach(&self, target: &str) -> Result<Box<dyn Stream>, Refusal> {
        match self {
            #[cfg(unix)]
            Self::Sockets(store) => {
                let service = store.service(target).map_err(|_| Refusal::Failed)?;
                match tokio::net::UnixStream::connect(service.dir().join("mesh.sock")).await {
                    Ok(stream) => Ok(Box::new(stream)),
                    Err(error) => Err(match error.kind() {
                        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => Refusal::Stopped,
                        // Linux: the backlog is full.
                        io::ErrorKind::WouldBlock => Refusal::Busy,
                        _ => Refusal::Failed,
                    }),
                }
            }
            #[cfg(not(unix))]
            Self::Sockets(_) => Err(Refusal::Failed),
            Self::Channels(_, queues) => {
                let queue = queues.lock().unwrap().get(target).cloned().ok_or(Refusal::Stopped)?;
                let (ours, theirs) = tokio::io::duplex(CHANNEL_BYTES);
                queue.try_send(Box::new(theirs)).map_err(|error| match error {
                    mpsc::error::TrySendError::Full(_) => Refusal::Busy,
                    mpsc::error::TrySendError::Closed(_) => Refusal::Stopped,
                })?;
                Ok(Box::new(ours))
            }
        }
    }
}

/// An accepted connection of another service, before it is answered.
pub struct Asked {
    pub from: String,
    stream: Box<dyn Stream>,
}
/// Reads the line within 5 s and looks whether the definition of `from` names
/// `me` in `connects`. `None`: it went away or was refused and answered.
pub async fn asked(store: &Store, me: &str, mut stream: Box<dyn Stream>) -> Option<Asked> {
    let line = match timeout(LINE, read_line(&mut stream)).await {
        Ok(Err(error)) if error.kind() != io::ErrorKind::InvalidData => return None,
        Ok(Ok(line)) => line,
        _ => String::new(),
    };
    let from = line.strip_prefix(r#"{"from":""#).and_then(|line| line.strip_suffix(r#""}"#)).unwrap_or_default();
    let asked = Asked { from: from.to_owned(), stream };
    match may_connect(store, from, me) {
        Ok(()) => Some(asked),
        Err(why) => {
            asked.refuse(why).await;
            None
        }
    }
}
fn may_connect(store: &Store, from: &str, me: &str) -> Result<(), Refusal> {
    let service = store.service(from).map_err(|_| Refusal::NotAllowed)?;
    match service.spec() {
        Ok(Some(spec)) if spec.connects.iter().any(|target| target == me) => Ok(()),
        Ok(_) => Err(Refusal::NotAllowed),
        Err(_) => Err(Refusal::Failed),
    }
}
impl Asked {
    /// From here on the bytes are those of the application.
    pub async fn accept(mut self) -> io::Result<Conn> {
        self.stream.write_all(b"{\"ok\":true}\n").await?;
        self.stream.flush().await?;
        Ok(Conn::Link(self.stream))
    }
    pub async fn refuse(mut self, why: Refusal) {
        let line = format!("{{\"ok\":false,\"reason\":\"{}\"}}\n", why.word());
        let _ = timeout(LINE, async {
            self.stream.write_all(line.as_bytes()).await?;
            self.stream.flush().await
        })
        .await;
    }
}

/// Byte by byte: what follows the line is not this function's. An end before
/// the newline is an error, `InvalidData` a line that is too long or no text.
async fn read_line(stream: &mut (impl AsyncReadExt + Unpin)) -> io::Result<String> {
    let mut line = Vec::new();
    loop {
        match stream.read_u8().await? {
            b'\n' => return String::from_utf8(line).map_err(|_| io::ErrorKind::InvalidData.into()),
            _ if line.len() == LINE_MAX => return Err(io::ErrorKind::InvalidData.into()),
            byte => line.push(byte),
        }
    }
}

#[cfg(test)]
#[path = "mesh_tests.rs"]
mod tests;
