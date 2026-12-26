use super::*;
use crate::service::store::TestHome;
use tokio::io::{AsyncWriteExt, DuplexStream, duplex};

fn logs(label: &str) -> (TestHome, PathBuf) {
    let home = TestHome::new(label);
    let logs = home.path.join("logs");
    (home, logs)
}
fn both(logs: &Path) -> (Vec<u8>, Vec<u8>) {
    let read = |name| fs::read(logs.join(name)).unwrap_or_default();
    (read("service.previous.log"), read("service.log"))
}
/// The service, and what the engine gives for it.
fn service() -> (DuplexStream, Attached) {
    let (ours, theirs) = duplex(4096);
    let (output, input) = tokio::io::split(theirs);
    let errors = tokio::sync::watch::channel(String::new()).1;
    (ours, Attached { output: Box::pin(output), errors, input: Box::pin(input) })
}

#[test]
fn two_files() {
    let (_home, logs) = logs("o-two");
    let mut expected = Vec::new();
    for (round, piece) in [&b"0123456"[..], b"789", b"abcdefghijklmnopqrstuvwxyz", b"", b"ABC\0\xff"].iter().enumerate() {
        // What earlier processes left is kept and counted.
        let mut log = Log::new(&logs, 10);
        log.write(piece);
        expected.extend(*piece);
        let (previous, current) = both(&logs);
        assert!(previous.len() <= 10 && current.len() <= 10, "round {round}");
        assert!(expected.ends_with(&[previous.clone(), current.clone()].concat()), "round {round}: a gap");
        assert_eq!(previous.len() + current.len(), expected.len().min(10 + (expected.len() - 1) % 10 + 1));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&logs), mode(&logs.join("service.log"))), (0o700, 0o600));
    }
}

/// Requirement 15.8: the service goes on when the file cannot be written.
#[tokio::test]
async fn unwritable() {
    let (_home, logs) = logs("o-un");
    fs::create_dir(&logs).unwrap();
    // A folder has the name of the file: every open fails.
    fs::create_dir(logs.join("service.log")).unwrap();
    let (mut service, attached) = service();
    let mut output = Output::follow(attached, logs.clone(), Vec::new());
    // More than the pipe holds, so it was read.
    service.write_all(&[b'x'; 100_000]).await.unwrap();
    service.write_all(b"y").await.unwrap();
    fs::remove_dir(logs.join("service.log")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut sent = 100_001;
    while !logs.join("service.log").exists() {
        assert!(std::time::Instant::now() < deadline);
        service.write_all(b"back\n").await.unwrap();
        sent += 5;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(service);
    output.finish().await;
    let text = String::from_utf8(both(&logs).1).unwrap();
    let (note, rest) = text.split_once('\n').unwrap();
    let lost: usize = note.strip_prefix("hamn: ").unwrap().split_once(' ').unwrap().0.parse().unwrap();
    assert_eq!(note, format!("hamn: {lost} bytes of output could not be written here"));
    assert_eq!(lost + rest.len(), sent, "every byte is there or counted");
    assert!(lost > 100_000 - 4096, "all that did not fit into the pipe any more");
}

#[test]
fn a_disk_that_fails_in_the_middle_is_noted() {
    let (_home, logs) = logs("o-mid");
    let mut log = Log::new(&logs, 10);
    log.write(b"0123456");
    // The file before is a folder with something in it: no rename.
    fs::create_dir_all(logs.join("service.previous.log/x")).unwrap();
    log.write(b"789abc");
    log.write(b"def");
    assert_eq!((both(&logs).1, log.lost), (b"0123456789".to_vec(), 6));
    fs::remove_dir_all(logs.join("service.previous.log")).unwrap();
    log.cap = 1000;
    log.write(b"g\n");
    assert_eq!(both(&logs).1, b"0123456789\nhamn: 6 bytes of output could not be written here\ng\n");
}

#[tokio::test]
async fn output_is_followed_to_its_end() {
    let (_home, logs) = logs("o-end");
    let (mut service, attached) = service();
    let mut output = Output::follow(attached, logs.clone(), Vec::new());
    service.write_all(b"first\nunfinished").await.unwrap();
    // The input stays open for as long as the service prints.
    let mut end = [0];
    let read = tokio::io::AsyncReadExt::read(&mut service, &mut end);
    assert!(tokio::time::timeout(Duration::from_millis(50), read).await.is_err());
    service.shutdown().await.unwrap();
    output.finish().await;
    note(&logs, "output was not received while Hamn was not running");
    note(&logs, "twice");
    let expected = "first\nunfinished\nhamn: output was not received while Hamn was not running\nhamn: twice\n";
    assert_eq!(String::from_utf8(both(&logs).1).unwrap(), expected);
}

#[tokio::test(start_paused = true)]
async fn finish_waits_2_seconds_for_a_stream_that_stays_open() {
    let (_home, logs) = logs("o-fin");
    let (mut service, attached) = service();
    let mut output = Output::follow(attached, logs, Vec::new());
    let start = tokio::time::Instant::now();
    output.finish().await;
    assert_eq!(start.elapsed(), FINISH);
    // And it is given up then.
    assert_eq!(tokio::io::AsyncReadExt::read(&mut service, &mut [0]).await.unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn a_link_is_neither_written_nor_read() {
    let (home, logs) = logs("o-link");
    fs::create_dir(&logs).unwrap();
    let other = home.path.join("other");
    fs::write(&other, "other\n").unwrap();
    std::os::unix::fs::symlink(&other, logs.join("service.log")).unwrap();
    note(&logs, "x");
    assert!(tail(&logs, 1, &[]).is_err());
    assert_eq!(fs::read(&other).unwrap(), b"other\n");
}

/// What one run printed, whichever file it went to, and nothing older.
#[test]
fn since_a_mark() {
    let (_home, logs) = logs("o-since");
    let since = |begin: &Mark| super::since(&logs, begin, &[]).unwrap();
    let nothing = mark(&logs).unwrap();
    assert!(since(&nothing).is_empty(), "no files");
    let mut log = Log::new(&logs, 16);
    log.write(b"old 1\nold 2\n");
    let begin = mark(&logs).unwrap();
    assert!(since(&begin).is_empty());
    log.write(b"new\n");
    assert_eq!(since(&begin), ["new"]);
    assert_eq!(since(&nothing), ["old 1", "old 2", "new"]);
    // The file is full: it is the previous one now, and goes on in a new one.
    log.write(b"1\n2\n");
    assert_eq!(both(&logs), (b"old 1\nold 2\nnew\n".to_vec(), b"1\n2\n".to_vec()));
    assert_eq!(since(&begin), ["new", "1", "2"]);
    // More than two files: only the last of it is there.
    log.write(b"0123456789abcdef\n0123456789abcdef\n");
    assert!(since(&begin).iter().all(|line| !line.contains("old")));
    // Somebody emptied it.
    fs::write(logs.join("service.log"), b"").unwrap();
    let begin = Mark { size: 1000, ..mark(&logs).unwrap() };
    Log::new(&logs, 16).write(b"x\n");
    assert_eq!(since(&begin), ["x"]);
}

/// At most 50 lines and 16 KiB, and never a part of a secret, which is hidden
/// before anything is cut.
#[test]
fn what_is_shown_is_bounded_and_has_no_secret() {
    let (_home, logs) = logs("o-shown");
    let begin = mark(&logs).unwrap();
    let mut log = Log::new(&logs, CAP);
    for line in 0..60 {
        log.write(format!("line {line} KEY=s3cret\u{1b}[31m\n").as_bytes());
    }
    let secrets = crate::build_text::patterns(vec![b"s3cret".to_vec(), b"first\nsecond part".to_vec()]);
    let since = |begin: &Mark| super::since(&logs, begin, &secrets).unwrap();
    let shown = since(&begin);
    assert_eq!((shown.len(), shown[0].as_str()), (50, "line 10 KEY=[redacted][31m"));
    log.write(b"[app] first\n[app] second part\n");
    assert_eq!(since(&begin)[48..], ["[app] [redacted]", "[app] [redacted]"]);

    // One line that is too long, whose secret would be cut in the middle.
    let begin = mark(&logs).unwrap();
    let long = [vec![b'x'; 1000], b"s3cret".to_vec(), vec![b'y'; SHOWN_MAX - 3]].concat();
    log.write(&long);
    let shown = since(&begin);
    assert_eq!((shown.len(), shown[0].len()), (1, SHOWN_MAX));
    assert!(!shown[0].contains("ret") && shown[0].starts_with("ed]y"), "{}", &shown[0][..10]);

    // What is read begins in the middle of one, which nobody can tell then. The
    // next one is whole, and neither may be shown.
    let secret = vec![vec![b'k'; 5000]];
    let begin = mark(&logs).unwrap();
    for _ in 0..30 {
        log.write(&[&secret[0][..], b"\n"].concat());
    }
    let shown = super::since(&logs, &begin, &secret).unwrap();
    assert!(shown.len() > 20 && shown.concat().replace("[redacted]", "").is_empty(), "{shown:?}");
}

#[test]
fn the_last_lines_of_both_files() {
    let (_home, logs) = logs("o-tail");
    let tail = |lines| super::tail(&logs, lines, &[]).unwrap();
    let texts = |lines: &[&str]| lines.iter().map(ToString::to_string).collect::<Vec<_>>();
    assert_eq!(tail(5), (vec![], false), "no files");
    fs::create_dir(&logs).unwrap();
    fs::write(logs.join("service.log"), "").unwrap();
    assert_eq!(tail(5), (vec![], false));
    fs::write(logs.join("service.previous.log"), "one\ntwo\nthr").unwrap();
    fs::write(logs.join("service.log"), "ee\n\nfour").unwrap();
    assert_eq!(tail(1), (texts(&["four"]), false));
    assert_eq!(tail(3), (texts(&["three", "", "four"]), false));
    assert_eq!(tail(9), (texts(&["one", "two", "three", "", "four"]), false));
    assert_eq!(tail(0), (vec![], false));
    fs::write(logs.join("service.log"), b"\n\0a\xe2\x82b\xc3\xa9\n").unwrap();
    assert_eq!(tail(1), (texts(&["\u{fffd}a\u{fffd}\u{fffd}b\u{e9}"]), false));
    assert_eq!(tail(2).0[0], "thr");
}

/// Also one that the answer begins in the middle of, or that has a line break.
#[test]
fn the_last_lines_without_a_secret() {
    let (_home, logs) = logs("o-tail-secret");
    fs::create_dir(&logs).unwrap();
    let write = |file: &str, text: &[u8]| fs::write(logs.join(file), text).unwrap();
    let secrets = crate::build_text::patterns(vec![b"hunter2".to_vec(), b"one\ntwo".to_vec()]);
    let tail = |lines| super::tail(&logs, lines, &secrets).unwrap();
    write("service.previous.log", b"\tkey=hun");
    write("service.log", b"ter2\x1b[0m\0\nhunter\none\ntwo\n");
    let texts = ["\tkey=[redacted]\u{1b}[0m\u{fffd}", "hunter", "[redacted]"].map(str::to_owned).to_vec();
    assert_eq!(tail(9), (texts, false));

    write("service.previous.log", b"");
    let mut text = b"hunter2".to_vec();
    text.resize(TAIL_MAX + 4, b'x');
    write("service.log", &text);
    let (lines, truncated) = tail(9);
    assert!(truncated && lines.len() == 1 && lines[0].starts_with('x'), "{}", &lines[0][..20]);
}

#[test]
fn the_size_counts_as_json_writes_it() {
    let letters = "\"\\\u{1}\u{8}\u{c}\r\t\u{7f}a\u{e9}\u{fffd}\u{1f600}";
    let size: usize = letters.chars().map(printed).sum();
    assert_eq!(size + 2, serde_json::to_string(letters).unwrap().len());

    // Each of these takes 5 bytes: "ab",
    assert_eq!(last_lines(b"ab\nab\nab\n", false, 9, 15), (vec!["ab".to_owned(); 3], false));
    assert_eq!(last_lines(b"ab\nab\nab\n", false, 9, 14), (vec!["ab".to_owned(); 2], true));
    assert_eq!(last_lines(b"ab\nab\nab\n", false, 2, 14), (vec!["ab".to_owned(); 2], false), "only 2 were asked");
    // What may be a part of a line is no line, but for the last one.
    assert_eq!(last_lines(b"ab\nab\nab\n", true, 9, 15), (vec!["ab".to_owned(); 2], true));
    assert_eq!(last_lines(b"abcdef\n", false, 9, 6), (vec!["def".to_owned()], true));
    assert_eq!(last_lines(b"ab\"\n", false, 9, 5), (vec!["\"".to_owned()], true));
    assert_eq!(last_lines(b"\n", false, 9, 9), (vec![String::new()], false));

    // Through the files: a line that is larger than an answer.
    let (_home, logs) = logs("o-size");
    fs::create_dir(&logs).unwrap();
    fs::write(logs.join("service.previous.log"), vec![b'p'; TAIL_MAX]).unwrap();
    fs::write(logs.join("service.log"), "end\n").unwrap();
    let (lines, truncated) = tail(&logs, 9, &[]).unwrap();
    assert!(truncated && lines.len() == 1 && lines[0].ends_with("ppend"));
    assert_eq!(serde_json::to_string(&lines[0]).unwrap().len() + 1, TAIL_MAX);
}

/// A service prints and the files are replaced while they are read: no line is
/// missing in the middle or there twice.
#[test]
fn it_is_read_while_it_is_written() {
    let (_home, logs) = logs("o-race");
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut log = Log::new(&logs, 4000);
            for line in 100_000.. {
                log.write(format!("{line}\n").as_bytes());
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
            }
        });
        let (mut read, deadline) = (0, std::time::Instant::now() + Duration::from_secs(20));
        while read < 300 && std::time::Instant::now() < deadline {
            let Ok((lines, _)) = tail(&logs, 300, &[]) else { continue };
            // The last may be there in part, the first begins in a file that went.
            let numbers: Vec<u32> = lines.iter().skip(1).filter_map(|line| line.parse().ok()).collect();
            let whole = &numbers[..numbers.len().saturating_sub(1)];
            assert!(whole.is_sorted_by(|a, b| a + 1 == *b), "{whole:?}");
            read += 1;
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(read, 300);
    });
}
/// The engine goes in the middle of a line, which can be that of a secret.
#[tokio::test]
async fn the_beginning_of_a_secret_is_not_written_when_the_output_breaks_off() {
    struct Broken;
    impl tokio::io::AsyncRead for Broken {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()))
        }
    }
    for (label, last, expected) in [("o-cut", "hunte", 1), ("o-cut-not", "", 0)] {
        let (_home, logs) = logs(label);
        let (_service, attached) = service();
        let printed = std::io::Cursor::new(format!("line\n{last}").into_bytes());
        let attached = Attached { output: Box::pin(AsyncReadExt::chain(printed, Broken)), ..attached };
        Output::follow(attached, logs.clone(), vec![b"hunter2".to_vec()]).finish().await;
        let text = String::from_utf8(both(&logs).1).unwrap();
        let (line, notes) = text.split_once('\n').unwrap();
        assert_eq!((line, notes.lines().filter(|line| line.starts_with("hamn: the output broke off")).count()), ("line", expected));
        assert!(!text.contains("hunt"), "{text}");
    }
}
