//! HTTP/1.1 for the fake engine and for the test that asks it and a real one:
//! one request for each connection.
use std::{collections::BTreeMap, io};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// A request, or an answer.
pub struct Message {
    /// `POST /containers/create HTTP/1.1` or `HTTP/1.1 201 Created`.
    pub first: String,
    /// Names in small letters.
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}
/// Whether an answer has a body, which its headers alone do not say.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Body {
    AsTold,
    /// An answer without a length goes on until the connection ends.
    ToTheEnd,
}

/// `None`: the other end is gone before the headers were whole.
pub async fn head(stream: &mut (impl AsyncBufRead + Unpin)) -> io::Result<Option<Message>> {
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line).await? == 0 {
            return Ok(None);
        }
        match line.trim_end() {
            "" => break,
            line => lines.push(line.to_owned()),
        }
    }
    let mut lines = lines.into_iter();
    let first = lines.next().unwrap_or_default();
    let headers = lines.filter_map(|line| {
        line.split_once(':').map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_owned()))
    });
    Ok(Some(Message { first, headers: headers.collect(), body: Vec::new() }))
}

/// Reads what belongs to `message`. A body that is cut is an error.
pub async fn body(stream: &mut (impl AsyncBufRead + Unpin), message: &mut Message, how: Body) -> io::Result<()> {
    if message.headers.get("transfer-encoding").is_some_and(|coding| coding == "chunked") {
        loop {
            let mut size = String::new();
            stream.read_line(&mut size).await?;
            let size = usize::from_str_radix(size.trim(), 16).map_err(|_| io::ErrorKind::UnexpectedEof)?;
            let at = message.body.len();
            message.body.resize(at + size + 2, 0);
            stream.read_exact(&mut message.body[at..]).await?;
            message.body.truncate(at + size);
            if size == 0 {
                return Ok(());
            }
        }
    }
    if let Some(length) = message.headers.get("content-length") {
        message.body.resize(length.parse().map_err(|_| io::ErrorKind::InvalidData)?, 0);
        stream.read_exact(&mut message.body).await?;
    } else if how == Body::ToTheEnd {
        stream.read_to_end(&mut message.body).await?;
    }
    Ok(())
}

/// `first` and the headers, each without its line end.
pub async fn send(
    stream: &mut (impl AsyncWrite + Unpin),
    first: &str,
    headers: &[(&str, String)],
    body: &[u8],
) -> io::Result<()> {
    let mut text = format!("{first}\r\n");
    for (name, value) in headers {
        text.push_str(&format!("{name}: {value}\r\n"));
    }
    text.push_str("\r\n");
    stream.write_all(&[text.as_bytes(), body].concat()).await?;
    stream.flush().await
}

/// The path and the query of a target, both decoded.
pub fn target(text: &str) -> (String, BTreeMap<String, String>) {
    let (path, query) = text.split_once('?').unwrap_or((text, ""));
    let pairs = query.split('&').filter(|pair| !pair.is_empty()).map(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        (decoded(&name.replace('+', " ")), decoded(&value.replace('+', " ")))
    });
    (decoded(path), pairs.collect())
}

fn decoded(text: &str) -> String {
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        let hex = |at: usize| after.get(at).and_then(|digit| (*digit as char).to_digit(16));
        rest = match (first, hex(0), hex(1)) {
            (b'%', Some(high), Some(low)) => {
                bytes.push((high * 16 + low) as u8);
                &after[2..]
            }
            _ => {
                bytes.push(*first);
                after
            }
        };
    }
    String::from_utf8_lossy(&bytes).into_owned()
}
