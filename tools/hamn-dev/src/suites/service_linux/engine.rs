//! What the scenarios ask of the engine themselves, one request on each
//! connection.
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// For each read and each write of a request.
const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 60 });

#[derive(Clone)]
pub struct Engine {
    pub socket: PathBuf,
}

/// Name and `State` of a container.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub state: String,
}
impl Container {
    pub fn is_service(&self) -> bool {
        self.name.contains(".service.")
    }
}

impl Engine {
    pub fn new(socket: &Path) -> Self {
        Self { socket: socket.to_owned() }
    }
    /// The status and the body. With HTTP/1.0 the body ends with the
    /// connection.
    pub fn send(&self, method: &str, path: &str, content: &str, body: &[u8]) -> (u16, Vec<u8>) {
        self.try_send(method, path, content, body).unwrap_or_else(|error| panic!("{method} {path}: {error}"))
    }
    fn try_send(&self, method: &str, path: &str, content: &str, body: &[u8]) -> std::io::Result<(u16, Vec<u8>)> {
        let mut stream = UnixStream::connect(&self.socket)?;
        stream.set_read_timeout(Some(PATIENCE))?;
        stream.set_write_timeout(Some(PATIENCE))?;
        let length = body.len();
        write!(
            stream,
            "{method} /v1.44{path} HTTP/1.0\r\nHost: docker\r\nContent-Type: {content}\r\nContent-Length: {length}\r\n\r\n"
        )?;
        stream.write_all(body)?;
        let mut answer = Vec::new();
        stream.read_to_end(&mut answer)?;
        let head = answer.windows(4).position(|bytes| bytes == b"\r\n\r\n").ok_or(std::io::ErrorKind::UnexpectedEof)?;
        let status = String::from_utf8_lossy(&answer[..head]).split(' ').nth(1).and_then(|code| code.parse().ok());
        Ok((status.ok_or(std::io::ErrorKind::InvalidData)?, answer.split_off(head + 4)))
    }
    pub fn answers(&self) -> bool {
        self.try_send("GET", "/_ping", "text/plain", b"").is_ok_and(|(status, _)| status == 200)
    }
    /// `None`: it is not there.
    pub fn get(&self, path: &str) -> Option<Value> {
        let (status, body) = self.send("GET", path, "application/json", b"");
        assert!(status == 200 || status == 404, "GET {path}: {status} {}", String::from_utf8_lossy(&body));
        (status == 200).then(|| serde_json::from_slice(&body).expect("JSON"))
    }
    /// What is gone already is no failure.
    pub fn change(&self, method: &str, path: &str) {
        let (status, body) = self.send(method, path, "application/json", b"");
        assert!(status < 400 || status == 404, "{method} {path}: {status} {}", String::from_utf8_lossy(&body));
    }
    /// Entries of a list that have the label of a home.
    pub fn labelled(&self, list: &str, home: &str) -> Vec<Value> {
        let filter = format!("%7B%22label%22%3A%5B%22dev.hamn.home%3D{home}%22%5D%7D");
        let answer = self.get(&format!("{list}filters={filter}")).expect("a list");
        // Volumes are in an object of their own.
        let rows = if answer.is_object() { answer["Volumes"].clone() } else { answer };
        rows.as_array().cloned().unwrap_or_default()
    }
    /// Of one home, the running ones and all others.
    pub fn containers(&self, home: &str) -> Vec<Container> {
        let text = |value: &Value| value.as_str().unwrap_or_default().trim_start_matches('/').to_owned();
        let rows = self.labelled("/containers/json?all=true&", home);
        let row =
            |row: &Value| Container { id: text(&row["Id"]), name: text(&row["Names"][0]), state: text(&row["State"]) };
        rows.iter().map(row).collect()
    }
    /// Everything that a home has in the engine.
    pub fn all_of(&self, home: &str) -> Vec<String> {
        let lists = ["/containers/json?all=true&", "/networks?", "/volumes?"].map(|list| self.labelled(list, home));
        let rows = lists.into_iter().flatten().map(|row| row.to_string());
        rows.chain(self.tags(home)).chain(self.helper_tags(home)).collect()
    }
    /// Removes it, and gives what of it is left.
    pub fn remove_all_of(&self, home: &str) -> Vec<String> {
        for container in self.containers(home) {
            self.remove_container(&container.id);
        }
        for network in self.labelled("/networks?", home) {
            self.change("DELETE", &format!("/networks/{}", network["Id"].as_str().unwrap_or_default()));
        }
        for volume in self.labelled("/volumes?", home) {
            self.change("DELETE", &format!("/volumes/{}", volume["Name"].as_str().unwrap_or_default()));
        }
        for tag in self.tags(home).into_iter().chain(self.helper_tags(home)) {
            self.change("DELETE", &format!("/images/{tag}?noprune=true"));
        }
        self.all_of(home)
    }
    /// Hamn, which was stopped just before, can still be removing it: the engine
    /// refuses a second removal, and its end is waited for.
    fn remove_container(&self, id: &str) {
        let path = format!("/containers/{id}?force=true&v=true");
        let until = Instant::now() + PATIENCE;
        loop {
            let (status, body) = self.send("DELETE", &path, "application/json", b"");
            if status < 400 || status == 404 {
                return;
            }
            let is_under_way = status == 409 && Instant::now() < until;
            assert!(is_under_way, "DELETE {path}: {status} {}", String::from_utf8_lossy(&body));
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    /// The tags that keep the images of a home's services.
    pub fn tags(&self, home: &str) -> Vec<String> {
        self.tags_in(&format!("hamn-service/{home}:"))
    }
    /// The name that a home gives the image of the connection helper.
    pub fn helper_tags(&self, home: &str) -> Vec<String> {
        self.tags_in(&format!("hamn-helper/{home}:"))
    }
    /// IDs of the images with the label of Hamn that have neither a name nor a file:
    /// what is left of one that took a tag from an image of the user. Nothing says
    /// whose they are.
    pub fn nameless_empty_images(&self) -> BTreeSet<String> {
        /// The layer of an import of no bytes.
        const OF_NOTHING: &str = "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let labelled = "%7B%22label%22%3A%5B%22dev.hamn.build%3D1%22%5D%7D";
        let images = self.get(&format!("/images/json?all=true&filters={labelled}")).expect("a list");
        let nameless = images.as_array().into_iter().flatten().filter(|image| image["RepoTags"].as_array().is_none_or(Vec::is_empty));
        let ids = nameless.filter_map(|image| image["Id"].as_str());
        // One can go between the two questions.
        let is_empty = |id: &&str| {
            self.get(&format!("/images/{id}/json")).is_some_and(|image| image["RootFS"]["Layers"] == json!([OF_NOTHING]))
        };
        ids.filter(is_empty).map(str::to_owned).collect()
    }
    fn tags_in(&self, repository: &str) -> Vec<String> {
        let images = self.get("/images/json").expect("a list");
        let tags = images.as_array().into_iter().flatten().flat_map(|image| image["RepoTags"].as_array());
        tags.flatten().filter_map(Value::as_str).filter(|tag| tag.starts_with(repository)).map(str::to_owned).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::tmp::TempDir;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    #[test]
    fn an_engine_that_reads_nothing_is_a_failure() {
        let directory = TempDir::new("hamn-engine-");
        let engine = Engine::new(&directory.path().join("engine"));
        // The connection is made and nobody takes it.
        let _listener = UnixListener::bind(&engine.socket).unwrap();
        let (sender, ended) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(engine.try_send("POST", "/images/create", "application/x-tar", &vec![0; 16 << 20]).is_err());
        });
        assert!(ended.recv_timeout(Duration::from_secs(20)).expect("it still writes"));
    }

    #[test]
    fn a_removal_that_is_under_way_is_waited_for() {
        let directory = TempDir::new("hamn-engine-");
        let engine = Engine::new(&directory.path().join("engine"));
        let listener = UnixListener::bind(&engine.socket).unwrap();
        let answers = std::thread::spawn(move || {
            for status in ["409 Conflict", "409 Conflict", "404 Not Found"] {
                let (mut client, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    client.read_exact(&mut byte).unwrap();
                    request.push(byte[0]);
                }
                write!(client, "HTTP/1.0 {status}\r\n\r\n").unwrap();
            }
        });
        engine.remove_container("1");
        answers.join().unwrap();
    }
}
