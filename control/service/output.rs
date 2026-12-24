//! logs/service.log: what the service prints, at most 10 MiB and one previous
//! file of that size, and the last lines of it for `vm logs`.
use super::engine::Attached;
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{io::AsyncReadExt, sync::Mutex};

/// Of each of the two files, which are cut there and not at a line.
const CAP: u64 = 10 << 20;
/// Of an answer of `tail`, as JSON writes the lines.
const TAIL_MAX: usize = 512 << 10;
const FINISH: Duration = Duration::from_secs(2);

/// Reads the output until it ends, whatever happens to the file: a write that
/// fails is retried with the next piece, and what was lost is noted in the
/// file when it can be written again. Dropped without `finish`, it goes on.
pub struct Output {
    task: tokio::task::JoinHandle<()>,
}
impl Output {
    pub fn follow(attached: Attached, logs: PathBuf) -> Self {
        let Attached { mut output, errors: _, input } = attached;
        let task = tokio::spawn(async move {
            let (mut log, mut buffer) = (Log::new(&logs, CAP), vec![0; 65536]);
            while let Ok(count @ 1..) = output.read(&mut buffer).await {
                log.write(&buffer[..count]);
            }
            // Dropped earlier it could close the attachment.
            drop(input);
        });
        Self { task }
    }
    /// Until the end of the stream, at most 2 s. Dropped, it has to be called
    /// again.
    pub async fn finish(&mut self) {
        if tokio::time::timeout(FINISH, &mut self.task).await.is_err() {
            self.task.abort();
        }
    }
}
/// The output of a run, there for whoever ends it from before the start of the
/// container on. A start that failed or was given up may have run, and an engine
/// keeps the attachment of a container that it did not start, which would write
/// what the next start prints a second time.
pub type Shared = Arc<Mutex<Option<Output>>>;
/// `Output::finish`, once; a call that is dropped leaves it to the next.
pub async fn finish(output: &Shared) {
    let mut output = output.lock().await;
    if let Some(output) = &mut *output {
        output.finish().await;
    }
    *output = None;
}

/// One line of Hamn in the file, such as that output was not received while
/// nobody was attached.
pub fn note(logs: &Path, line: &str) {
    let mut log = Log::new(logs, CAP);
    if let Err(error) = log.append_note(line) {
        log.complain(&error);
    }
}

struct Log {
    path: PathBuf,
    previous: PathBuf,
    cap: u64,
    /// With its size. `None`: to be opened by the next write.
    file: Option<(File, u64)>,
    /// Bytes that could not be written since the last note.
    lost: u64,
}
impl Log {
    fn new(logs: &Path, cap: u64) -> Self {
        let (path, previous) = (logs.join("service.log"), logs.join("service.previous.log"));
        Self { path, previous, cap, file: None, lost: 0 }
    }
    fn write(&mut self, bytes: &[u8]) {
        if self.lost > 0 {
            if self.append_note(&format!("{} bytes of output could not be written here", self.lost)).is_err() {
                self.lost += bytes.len() as u64;
                return;
            }
            self.lost = 0;
        }
        let mut rest = bytes;
        if let Err(error) = self.append(&mut rest) {
            self.lost = rest.len() as u64;
            self.complain(&error);
        }
    }
    fn complain(&self, error: &io::Error) {
        eprintln!("hamn: cannot write {}: {error}", self.path.display());
    }
    /// On a line of its own, also after an unfinished one of the service.
    fn append_note(&mut self, text: &str) -> io::Result<()> {
        let (file, size) = self.open()?;
        let mut last = *b"\n";
        if *size > 0 {
            file.seek(SeekFrom::End(-1))?;
            file.read_exact(&mut last)?;
        }
        let begin = if last == *b"\n" { "" } else { "\n" };
        self.append(&mut format!("{begin}hamn: {text}\n").as_bytes())
    }
    /// Takes from `rest` what was written.
    fn append(&mut self, rest: &mut &[u8]) -> io::Result<()> {
        let result = self.try_append(rest);
        if result.is_err() {
            self.file = None;
        }
        result
    }
    fn try_append(&mut self, rest: &mut &[u8]) -> io::Result<()> {
        while !rest.is_empty() {
            let cap = self.cap;
            let (file, size) = self.open()?;
            if *size >= cap {
                self.file = None;
                fs::rename(&self.path, &self.previous)?;
                continue;
            }
            let room = rest.len().min((cap - *size) as usize);
            match file.write(&rest[..room]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(count) => {
                    *size += count as u64;
                    *rest = &rest[count..];
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
    fn open(&mut self) -> io::Result<&mut (File, u64)> {
        if self.file.is_none() {
            if let Some(logs) = self.path.parent() {
                make_private(logs)?;
            }
            let file = plain(&self.path, OpenOptions::new().read(true).append(true).create(true))?;
            let size = file.metadata()?.len();
            self.file = Some((file, size));
        }
        Ok(self.file.as_mut().expect("opened above"))
    }
}

fn make_private(directory: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), expect(unused_mut, reason = "the folder of the service is private already there"))]
    let mut make = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut make, 0o700);
    match make.create(directory) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        made => made,
    }
}
/// A regular file and never what a link leads to.
fn plain(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    #[cfg(unix)]
    let options = {
        use std::os::unix::fs::OpenOptionsExt;
        // A pipe in its place would block the open.
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
    };
    #[cfg(windows)]
    let options = {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
    };
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "it is no plain file"));
    }
    Ok(file)
}

/// The last of both files, taken as one text: at most `lines` and 512 KiB as
/// JSON writes them; `true` when asked lines were left out for the size. Of a
/// last line that is larger by itself the end is kept, and an unfinished one
/// counts. Without files there are none. A NUL and each byte that is not UTF-8
/// become U+FFFD; other control characters stay, so whoever shows a line on a
/// terminal removes them.
pub fn tail(logs: &Path, lines: usize) -> io::Result<(Vec<String>, bool)> {
    let (bytes, cut) = end_of(logs, TAIL_MAX)?;
    Ok(last_lines(&bytes, cut, lines, TAIL_MAX))
}
/// The last `most` bytes, and whether there are more before them.
fn end_of(logs: &Path, most: usize) -> io::Result<(Vec<u8>, bool)> {
    let log = Log::new(logs, CAP);
    // The previous file changes only when another one takes its place.
    let stamp = || match fs::symlink_metadata(&log.previous) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        found => found.and_then(|found| Ok(Some((found.modified()?, found.len())))),
    };
    let open = |path: &Path| match plain(path, OpenOptions::new().read(true)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        file => file.map(Some),
    };
    for _ in 0..5 {
        let before = stamp()?;
        let files = [open(&log.previous)?, open(&log.path)?];
        if stamp()? != before {
            continue;
        }
        let (mut bytes, mut cut) = (Vec::new(), false);
        for mut file in files.into_iter().rev().flatten() {
            let size = file.metadata()?.len();
            let take = size.min((most - bytes.len()) as u64);
            file.seek(SeekFrom::Start(size - take))?;
            let mut part = Vec::new();
            file.take(take).read_to_end(&mut part)?;
            part.append(&mut bytes);
            (bytes, cut) = (part, cut || take < size);
        }
        return Ok((bytes, cut));
    }
    Err(io::Error::new(io::ErrorKind::WouldBlock, "the log is written too fast to be read"))
}
/// `cut`: there is more before `bytes`, so their first line may be a part.
fn last_lines(bytes: &[u8], cut: bool, lines: usize, most: usize) -> (Vec<String>, bool) {
    let mut found = VecDeque::new();
    if bytes.is_empty() {
        return (Vec::new(), false);
    }
    let mut rest = Some(bytes.strip_suffix(b"\n").unwrap_or(bytes));
    let mut left = most;
    while found.len() < lines
        && let Some(text) = rest
    {
        let newline = text.iter().rposition(|byte| *byte == b'\n');
        rest = newline.map(|newline| &text[..newline]);
        let line = readable(&text[newline.map_or(0, |newline| newline + 1)..]);
        // The quotes and a comma.
        let size = 3 + line.chars().map(printed).sum::<usize>();
        if size > left || (cut && newline.is_none()) {
            if found.is_empty() {
                found.push_front(end_of_line(&line, left));
            }
            return (found.into(), true);
        }
        left -= size;
        found.push_front(line);
    }
    (found.into(), false)
}
fn end_of_line(line: &str, most: usize) -> String {
    let mut left = most - 3;
    let fits = line.char_indices().rev().take_while(|(_, letter)| match left.checked_sub(printed(*letter)) {
        Some(less) => {
            left = less;
            true
        }
        None => false,
    });
    line[fits.last().map_or(line.len(), |(start, _)| start)..].to_owned()
}
fn readable(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len());
    for chunk in bytes.utf8_chunks() {
        text.extend(chunk.valid().chars().map(|letter| if letter == '\0' { '\u{fffd}' } else { letter }));
        text.extend(chunk.invalid().iter().map(|_| '\u{fffd}'));
    }
    text
}
/// Bytes in JSON.
fn printed(letter: char) -> usize {
    match letter {
        '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
        '\0'..='\u{1f}' => 6,
        _ => letter.len_utf8(),
    }
}

#[cfg(test)]
#[path = "output_tests.rs"]
mod tests;
