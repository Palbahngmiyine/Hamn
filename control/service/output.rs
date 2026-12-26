//! logs/service.log: what the service prints, at most 10 MiB and one previous
//! file of that size, and the last lines of it for `vm logs`.
use super::engine::Attached;
use crate::build_text::{Hiding, hidden, redacted};
use std::{
    collections::VecDeque,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{io::AsyncReadExt, sync::Mutex};

/// Of each of the two files, which are cut there and not at a line.
const CAP: u64 = 10 << 20;
/// Of an answer of `tail`, as JSON writes the lines.
const TAIL_MAX: usize = 512 << 10;
/// Of what one run printed: read at most, and shown at most, as on macOS.
const PRINTED_MAX: usize = 128 << 10;
const SHOWN_LINES: usize = 50;
const SHOWN_MAX: usize = 16 << 10;
const FINISH: Duration = Duration::from_secs(2);

/// Reads the output until it ends, whatever happens to the file: a write that
/// fails is retried with the next piece, and what was lost is noted in the
/// file when it can be written again. Dropped without `finish`, it goes on.
pub struct Output {
    task: tokio::task::JoinHandle<()>,
}
impl Output {
    /// What belongs to one of `secrets` (`build_text::patterns`) is not written: a
    /// later version of the service does not know them any more. The beginning of
    /// one waits for the rest, and is lost when `finish` gives the output up or the
    /// engine breaks it off.
    pub fn follow(attached: Attached, logs: PathBuf, secrets: Vec<Vec<u8>>) -> Self {
        let Attached { mut output, errors: _, input } = attached;
        let task = tokio::spawn(async move {
            let (mut log, mut hiding, mut buffer) = (Log::new(&logs, CAP), Hiding::new(secrets), vec![0; 65536]);
            let is_whole = loop {
                match output.read(&mut buffer).await {
                    Ok(0) => break true,
                    Ok(count) => log.write(&hiding.next(&buffer[..count])),
                    Err(_) => break false,
                }
            };
            let begun = hiding.end();
            if is_whole {
                log.write(&begun);
            } else if !begun.is_empty() {
                // The rest of a secret may have been printed.
                note(&logs, "the output broke off; its last bytes can be the beginning of a secret and are left out");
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
/// terminal removes them. What belongs to one of `secrets` is hidden as by `since`.
pub fn tail(logs: &Path, lines: usize, secrets: &[Vec<u8>]) -> io::Result<(Vec<String>, bool)> {
    let (bytes, cut) = end_of(logs, TAIL_MAX)?;
    // The end of a secret that began before the text looks like other text.
    let longest = secrets.iter().map(Vec::len).max().filter(|_| cut).unwrap_or(0);
    Ok(last_lines(&hidden(after(&bytes, secrets, longest), secrets, usize::MAX), cut, lines, TAIL_MAX))
}
/// How far the files have come. Taken while the service does not run, it
/// separates what the next run prints from what earlier ones did.
pub struct Mark {
    size: u64,
    previous: Previous,
}
/// The previous file changes only when another one takes its place. `None`:
/// there is none.
type Previous = Option<(SystemTime, u64)>;
pub fn mark(logs: &Path) -> io::Result<Mark> {
    let log = Log::new(logs, CAP);
    let size = stamp(&log.path)?.map_or(0, |(_, size)| size);
    Ok(Mark { size, previous: stamp(&log.previous)? })
}
fn stamp(path: &Path) -> io::Result<Previous> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        found => found.and_then(|found| Ok(Some((found.modified()?, found.len())))),
    }
}
/// The last lines since `begin` that can be shown in a result: at most 50 and
/// 16 KiB, without control characters. What belongs to one of `secrets`
/// (`build_text::patterns`, so none is empty) is hidden before anything is cut. After an end of the
/// run: a line that is printed meanwhile can be missing, an older one is never
/// there.
pub fn since(logs: &Path, begin: &Mark, secrets: &[Vec<u8>]) -> io::Result<Vec<String>> {
    // Before the text is read, which can only get more.
    let now = mark(logs)?;
    let before = now.previous.filter(|_| now.previous != begin.previous).map_or(0, |(_, size)| size);
    let whole = before + now.size;
    // Shorter than it was: somebody emptied it.
    let printed = whole.checked_sub(begin.size).unwrap_or(now.size);
    let (bytes, _) = end_of(logs, PRINTED_MAX)?;
    let taken = bytes.len().min(usize::try_from(printed).unwrap_or(usize::MAX));
    let mut text = &bytes[bytes.len() - taken..];
    if (taken as u64) < printed {
        // The end of a secret that began before the text looks like other text.
        text = after(text, secrets, secrets.iter().map(Vec::len).max().unwrap_or(0));
    }
    let mut lines = VecDeque::new();
    if text.is_empty() {
        return Ok(Vec::new());
    }
    let mut left = SHOWN_MAX;
    for line in text.strip_suffix(b"\n").unwrap_or(text).rsplit(|byte| *byte == b'\n').take(SHOWN_LINES) {
        let mut line = redacted(line, secrets, line.len());
        if line.len() > left {
            if !lines.is_empty() {
                break;
            }
            line.drain(..line.ceil_char_boundary(line.len() - left));
        }
        left -= line.len();
        lines.push_front(line);
    }
    Ok(lines.into())
}
/// Without its first `from` bytes and what is left of a secret there.
fn after<'a>(text: &'a [u8], secrets: &[Vec<u8>], mut from: usize) -> &'a [u8] {
    let over = |from: usize| {
        let ends = secrets.iter().filter_map(|secret| {
            let mut begins = from.saturating_sub(secret.len() - 1)..from.min(text.len());
            begins.rfind(|at| text[*at..].starts_with(secret)).map(|begin| begin + secret.len())
        });
        ends.max()
    };
    while let Some(end) = over(from) {
        from = end;
    }
    &text[from.min(text.len())..]
}
/// The last `most` bytes, and whether there are more before them.
fn end_of(logs: &Path, most: usize) -> io::Result<(Vec<u8>, bool)> {
    let log = Log::new(logs, CAP);
    let open = |path: &Path| match plain(path, OpenOptions::new().read(true)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        file => file.map(Some),
    };
    for _ in 0..5 {
        let before = stamp(&log.previous)?;
        let files = [open(&log.previous)?, open(&log.path)?];
        if stamp(&log.previous)? != before {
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
