//! The ways in which others ask Hamn to end, but for Ctrl-C: SIGTERM, a
//! terminal that goes away (its window is closed, its SSH session ends), and
//! on Windows a console that closes. What Hamn started in a process group of
//! its own hears nothing of a lost terminal, so Hamn has to end it.
use std::io;

#[cfg(unix)]
pub struct Termination {
    terminate: tokio::signal::unix::Signal,
    /// None when SIGHUP is ignored, as under nohup: it stays so.
    hangup: Option<tokio::signal::unix::Signal>,
}

#[cfg(unix)]
impl Termination {
    /// Takes the signals from here on; needs a Tokio runtime.
    pub fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        // SAFETY: with a null action sigaction only writes the present one to
        // the local, for which all zero is a valid value.
        let ignored = unsafe {
            let mut present: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut present) == 0
                && present.sa_sigaction == libc::SIG_IGN
        };
        Ok(Self {
            terminate: signal(SignalKind::terminate())?,
            hangup: if ignored { None } else { Some(signal(SignalKind::hangup())?) },
        })
    }

    /// Returns at the next request to end. Dropping the future loses none.
    pub async fn recv(&mut self) {
        let hangup = async {
            match &mut self.hangup {
                Some(signal) => signal.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! { _ = self.terminate.recv() => {}, _ = hangup => {} }
    }
}

#[cfg(windows)]
pub struct Termination(tokio::signal::windows::CtrlClose);

#[cfg(windows)]
impl Termination {
    pub fn new() -> io::Result<Self> {
        tokio::signal::windows::ctrl_close().map(Self)
    }

    pub async fn recv(&mut self) {
        self.0.recv().await;
    }
}
