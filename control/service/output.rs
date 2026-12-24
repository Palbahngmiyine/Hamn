//! logs/service.log: what the service prints, at most 10 MiB and one previous
//! file of that size, and the last lines of it for `vm logs`.
use super::engine::Attached;
use std::path::{Path, PathBuf};

/// Reads the output until it ends, whatever happens to the file: a write that
/// fails is retried with the next piece, and what was lost is noted in the
/// file when it can be written again.
pub struct Output {
    task: tokio::task::JoinHandle<()>,
}
impl Output {
    pub fn follow(_attached: Attached, _logs: PathBuf) -> Self {
        todo!()
    }
    /// Until the end of the stream, at most 2 s.
    pub async fn finish(self) {
        todo!()
    }
}
/// One line of Hamn in the file, such as that output was not received while
/// nobody was attached.
pub fn note(_logs: &Path, _line: &str) {
    todo!()
}
/// At most `lines` and 512 KiB; `true` when older ones were left out.
pub fn tail(_logs: &Path, _lines: usize) -> std::io::Result<(Vec<String>, bool)> {
    todo!()
}
