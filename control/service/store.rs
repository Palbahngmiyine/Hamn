//! ~/.hamn on Linux and Windows: where each record is, its form, and the
//! locks. Decides no order of writes: that is its callers',
//! except between the two files of one replacement.
//!
//! Every record is one JSON object with `schemaVersion: 1`, at most 64 KiB (the
//! one with a whole config.yaml: twice that), in a private file replaced as a
//! whole. An unknown or repeated member, another version or a wrong type is
//! `recordInvalid` with the path, never a guess. The version is this file's:
//! `write` sets it whatever the caller has there. All calls block for the disk
//! only, milliseconds, but for `update_*`, which can wait 5 s for a lock.
//!
//! Nothing here makes a folder to look at something. `~/.hamn` and the folder of
//! a service come with the first lock or record.
use super::{
    clock,
    policy::{
        self, Definition, Host, Set, TEXT_CAP,
        identity::{Home, Names},
        system::System,
    },
    spec::{self, Spec},
};
use crate::{
    model::{Failure, Result},
    private_files::{self, Lock},
};
use serde::{Deserialize, Serialize, de};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fmt, fs, io,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
#[cfg(test)]
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

const CONFIG: &str = "config.yaml";
const HOLDINGS: &str = "service-engine.json";
const OPERATION: &str = "operation.json";
const DELETED: &str = "deleted";
const OPEN_LIST: &str = ".service-host.json";
const RECORD_CAP: usize = 64 << 10;
/// As on macOS: JSON writes a quote, a backslash and the end of a line as two
/// bytes, and config.yaml has no other character that grows.
const REPLACEMENT_CAP: usize = 2 * TEXT_CAP + 1024;

pub struct Store {
    pub root: PathBuf,
    pub home: Home,
    pub system: System,
}

/// Where an engine is, as recorded. `policy::engine::Address` and the way
/// through a distribution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub enum Place {
    Unix(String),
    Pipe(String),
    Wsl { distribution: String, socket: String },
}

/// service-engine.json: what this service has in an engine. It outlives
/// `vm delete`, because the volume does.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Holdings {
    pub schema_version: u32,
    /// The hash that is in all names; another one now: the computer's
    /// machine-id, the user or the home folder has changed.
    pub home: String,
    pub place: Place,
    /// `ID` of `/info`: two addresses can be one engine.
    pub engine_id: String,
    /// Who opens the address: `systemd` or `resident`; `None` before the first
    /// `vm start`. A `vm stop` asks this one and no other.
    pub opener: Option<Kind>,
    pub volume: Option<Volume>,
    pub network_id: Option<String>,
    /// By number: the container of the definition and that of a replacement
    /// record. An entry goes with its container.
    pub containers: BTreeMap<String, Made>,
    /// The IDs of the images that have the tag of this service and that nobody but
    /// Hamn made: they go with it (requirement 12.17). Nothing in an image tells
    /// that, since one that is built from it inherits its labels.
    #[serde(default)]
    pub built_images: BTreeSet<String>,
    /// Written before a lost container is made again; milliseconds since 1970.
    /// The next registration clears it (requirement 13.10).
    pub root_disk_lost_ms: Option<i64>,
    /// `clock::boot` of this computer when the engine was seen to run on its
    /// kernel. While it is the same, no helper has to be asked.
    pub shared_kernel: Option<String>,
    pub isolation: Option<Passed>,
    /// `NotApplied` as shown: key and what applies instead.
    pub not_applied: Vec<(String, Option<String>)>,
}
/// `value`: the random text of its label. `size_gib`: `data.sizeGiB`, which
/// stays when the service is deleted and cannot change (requirement
/// 1.7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Volume {
    pub value: String,
    pub size_gib: u32,
}
/// `id` proves that a container with our labels is ours, whatever its name is
/// now. The volumes are to be removed when the container is gone.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Made {
    pub id: String,
    pub anonymous_volumes: Vec<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Systemd,
    Resident,
}
/// Under what the isolation of the service's network was seen to work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Passed {
    pub network_id: String,
    pub default_bridge_id: String,
    pub engine_version: String,
    pub firewall: Option<String>,
    pub boot_id: String,
}

/// service-on.json: this service may use its memory now.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct On {
    pub schema_version: u32,
    pub place: Place,
    pub engine_id: String,
    pub memory_mib: u32,
    pub boot_id: String,
    pub host_boot: String,
}

/// service-start.json: the `vm start` that waits, and what it wants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Start {
    pub schema_version: u32,
    pub token: String,
    /// It has opened the address, or taken it over from a start that had and has
    /// no answer: nobody was told that it is open.
    #[serde(default)]
    pub opens: bool,
}

/// service-replacement.json: how to go back. Written before the running
/// service is stopped. Holds secrets, as config.yaml does.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Replacement {
    pub schema_version: u32,
    /// The whole config.yaml before the change, with the number of the
    /// container in `stored.rootDisk`.
    pub previous_config: String,
    /// Before this replacement: the way back does not start it.
    pub was_stopped: bool,
}
/// service-answered.json: the config.yaml that answered while a replacement
/// record was there. No later outcome takes it back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Answered {
    pub schema_version: u32,
    pub version: String,
}

/// service-result.json, the members of macOS (design 5.4).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Outcome {
    pub schema_version: u32,
    pub result: String,
    pub reason: Option<String>,
    pub time_ms: i64,
    pub message: Option<String>,
    /// The engine's.
    pub exit_code: Option<i64>,
    /// What the code can stand for: the engine tells of no signal.
    pub signal: Option<i32>,
    /// `true`, or not known: an engine does not see every kill for want of memory.
    pub out_of_memory: Option<bool>,
    pub listening_ports: Option<Vec<u16>>,
    pub refusal: Option<serde_json::Value>,
    /// When the memory was last measured for a wake that was then admitted or
    /// refused, also an earlier one.
    pub judged_ms: Option<i64>,
    pub failures: u32,
    pub last_failure_ms: Option<i64>,
    /// `Start::token` that this answers.
    pub token: Option<String>,
}

/// The locks, in the order in which one process takes them. A process that
/// holds one never waits for an earlier one.
pub enum LockName {
    /// Who may add, change or remove a service, of all services of this home.
    Registration,
    /// Per service: a replacement runs. Never waited for: held means alive.
    Replacing(String),
    /// Per service: who starts, stops or cleans its containers.
    Lifecycle(String),
    /// Memory is measured and promised.
    Admission,
    /// The helper image is looked for and loaded.
    Helper,
    /// One change of service-engine.json or operation.json of a service.
    Records(String),
    /// One write of the open list.
    OpenList,
    /// The life of the resident process, so held while it takes all the others.
    /// Waited for only by one that starts, 2 s, which holds nothing then.
    Host,
}

/// operation.json: what `lastOperation` shows, and the last wish of the user
/// that a replacement has to follow. No member of a process.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Operation {
    pub schema_version: u32,
    pub operation: String,
    pub phase: String,
    pub status: String,
    pub time_ms: i64,
    /// When the user last wanted it off. Every other writer keeps it.
    pub stopped_ms: Option<i64>,
    /// `None` while it runs, and in a record of before this member.
    #[serde(default)]
    pub end: Option<End>,
}
/// As on macOS: 0 and no text, 130 after a cancellation, else 1.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct End {
    pub exit_code: i32,
    pub error: String,
}

impl LockName {
    fn path(&self, root: &Path) -> PathBuf {
        let locks = root.join(".locks");
        match self {
            Self::Registration => locks.join(".services.lock"),
            Self::Replacing(name) => locks.join(format!("{name}.replacing.lock")),
            Self::Lifecycle(name) => locks.join(format!("{name}.lock")),
            Self::Admission => locks.join(".admission.lock"),
            Self::Helper => locks.join(".helper.lock"),
            Self::Records(name) => locks.join(format!("{name}.records.lock")),
            Self::OpenList => locks.join(".service-host.lock"),
            Self::Host => root.join(".service-host.lock"),
        }
    }
    /// The failure of who waited in vain.
    fn held(&self) -> Failure {
        let why = match self {
            Self::Registration => "another command adds, changes or removes a service".into(),
            Self::Replacing(name) => format!("service {name} is being replaced"),
            Self::Lifecycle(name) => format!("another command or a run holds service {name}"),
            Self::Admission => "another service is being started".into(),
            Self::Helper => "another command loads the image of the helper".into(),
            Self::Records(name) => format!("another process writes the records of service {name}"),
            Self::OpenList => "another command writes the list of open services".into(),
            Self::Host => "hamn service-host runs already".into(),
        };
        Failure::new("conflict", why)
    }
}

impl Store {
    /// The home of this process (`platform::config_home`), its user and, on
    /// Linux, the /etc/machine-id. A missing home or user is not guessed:
    /// failure. A computer without a machine-id, or with an empty one, has none
    /// (requirement 13.18), and one that cannot be read is a failure.
    pub fn open() -> Result<Self> {
        let home = crate::platform::config_home(cfg!(windows), |name| std::env::var_os(name));
        #[cfg(unix)]
        // SAFETY: it has no argument and cannot fail.
        let user = unsafe { libc::geteuid() }.to_string();
        #[cfg(windows)]
        let user = private_files::windows_files::current_user()
            .map_err(|error| Failure::new("operationFailed", format!("cannot tell which user this is: {error}")))?
            .text;
        let machine = if cfg!(target_os = "linux") { machine_id(Path::new("/etc/machine-id"))? } else { None };
        Self::at(home, &user, machine.as_deref())
    }
    /// Whether a program finds this home that Windows starts at the login of the
    /// user, which has no HOME of a shell.
    pub fn is_found_at_login(&self) -> bool {
        // Those of the tests are nowhere else.
        if cfg!(any(not(windows), test)) {
            return true;
        }
        let home = crate::platform::config_home(true, |name| std::env::var_os(name).filter(|_| name != "HOME"));
        Self::at(home, "", None).is_ok_and(|found| found.root == self.root)
    }
    fn at(home: Option<OsString>, user: &str, machine_id: Option<&str>) -> Result<Self> {
        let unusable = |why: String| Failure::new("operationFailed", format!("no home folder: {why}"));
        let home = PathBuf::from(home.unwrap_or_default());
        if !home.is_absolute() {
            return Err(unusable("HOME is not set to an absolute path".into()));
        }
        // Not that of `.hamn` alone, which may not be there yet: the hash has to
        // be the same before and after it is made.
        let resolved = |path: &Path| fs::canonicalize(path);
        let home = resolved(&home).map_err(|error| unusable(format!("{}: {error}", home.display())))?;
        let root = home.join(".hamn");
        let root = match resolved(&root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => root,
            found => found.map_err(|error| unusable(format!("{}: {error}", root.display())))?,
        };
        Ok(Self {
            home: Home::new(user, root.as_os_str().as_encoded_bytes(), machine_id),
            system: if cfg!(windows) { System::Windows } else { System::Linux },
            root,
        })
    }
    /// `invalidRequest` for a name that no service can have, and on Windows for
    /// one that differs from that of another service only in its case: both
    /// would have one folder, but labels, containers and entries of the
    /// open list of their own.
    pub fn service<'a>(&'a self, name: &'a str) -> Result<Service<'a>> {
        let is_windows = self.system == System::Windows;
        // ~/.hamn/cache is Hamn's own.
        let is_cache = name == "cache" || is_windows && name.eq_ignore_ascii_case("cache");
        if is_cache || self.home.service(name).is_none() {
            return Err(Failure::new("invalidRequest", "invalid service name"));
        }
        if is_windows && let Some(there) = self.spelled(name)?.filter(|there| there != name) {
            let why = format!("the folder of {name} is that of {there} on Windows, which does not tell them apart");
            return Err(Failure::new("invalidRequest", why));
        }
        Ok(Service { store: self, name })
    }
    /// How the folder is written that Windows finds under `name`.
    pub fn spelled(&self, name: &str) -> Result<Option<String>> {
        let entries = self.entries()?;
        Ok(entries.into_iter().find(|there| there.eq_ignore_ascii_case(name)))
    }
    /// What `~/.hamn` holds, but for names that are no text.
    fn entries(&self) -> Result<Vec<String>> {
        let failed = |error| failed("list", &self.root, error);
        let entries = match fs::read_dir(&self.root) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            entries => entries.map_err(failed)?,
        };
        let mut names = Vec::new();
        for entry in entries {
            names.extend(entry.map_err(failed)?.file_name().into_string());
        }
        Ok(names)
    }
    /// Every directory with a config.yaml, sorted, also of a deleted service;
    /// each may be unreadable.
    pub fn services(&self) -> Result<Vec<String>> {
        let mut names = self.entries()?;
        names.retain(|name| {
            self.service(name).is_ok_and(|service| exists(&service.dir().join(CONFIG)).unwrap_or(true))
        });
        names.sort();
        Ok(names)
    }
    /// All of them for the checks of design 5.6 and for the targets of a start.
    /// A service that cannot be read is in it as such.
    pub fn set(&self) -> Result<Set> {
        let failed = |error| Failure::new("operationFailed", format!("cannot compare the services: {}", why(&error)));
        let mut set = Set::new().map_err(failed)?;
        for name in self.services()? {
            match self.service(&name)?.definition() {
                Ok(Some(definition)) => set.add(definition),
                Ok(None) => set.add_deleted(&name),
                Err(unreadable) => set.add_unreadable(&name, &unreadable.message),
            }
            .map_err(failed)?;
        }
        Ok(set)
    }
    /// Waits by trying every 100 ms (awake time). `conflict` after `wait`,
    /// `cancelled` when `cancel` fires first, with what was waited for.
    pub async fn lock(&self, name: LockName, wait: Duration, cancel: &CancellationToken) -> Result<Lock> {
        let end = tokio::time::Instant::now() + wait;
        let mut why = "operation cancelled".to_owned();
        loop {
            if cancel.is_cancelled() {
                return Err(Failure::new("cancelled", why));
            }
            if let Some(lock) = self.look(&name)? {
                return Ok(lock);
            }
            why = format!("cancelled while {}", name.held().message);
            let left = end.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(name.held());
            }
            tokio::select! {
                () = cancel.cancelled() => {}
                () = tokio::time::sleep(left.min(Duration::from_millis(100))) => {}
            }
        }
    }
    pub fn try_lock(&self, name: LockName) -> Result<Option<Lock>> {
        self.look(&name)
    }
    /// Held means alive for `Replacing`, and who only looks holds it for a
    /// moment too. So each look at it is under `Records`: one that looks is
    /// never taken for a replacement, by another one or by a replacement.
    fn look(&self, name: &LockName) -> Result<Option<Lock>> {
        let _looking = match name {
            LockName::Replacing(service) => Some(self.records(service)?),
            _ => None,
        };
        self.take(name)
    }
    fn take(&self, name: &LockName) -> Result<Option<Lock>> {
        if let LockName::Replacing(service) | LockName::Lifecycle(service) | LockName::Records(service) = name {
            self.service(service)?;
        }
        self.make_root()?;
        let path = name.path(&self.root);
        private_files::try_lock(&path).map_err(|error| failed("lock", &path, error))
    }
    /// For a moment of another process, so without `await`: at most 5 s, since
    /// its holders only write a file.
    fn records(&self, service: &str) -> Result<Lock> {
        let name = LockName::Records(service.to_owned());
        let start = Instant::now();
        loop {
            if let Some(lock) = self.take(&name)? {
                return Ok(lock);
            }
            if start.elapsed() > Duration::from_secs(5) {
                return Err(name.held());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    /// `private_files` makes the folder of a file and none above it.
    fn make_root(&self) -> Result<()> {
        #[cfg(unix)]
        let made = {
            use std::os::unix::fs::DirBuilderExt;
            match fs::DirBuilder::new().mode(0o700).create(&self.root) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
                made => made,
            }
        };
        #[cfg(windows)]
        let made = private_files::windows_files::current_user()
            .and_then(|user| private_files::windows_files::private_directory(&self.root, &user))
            .map(drop);
        made.map_err(|error| failed("make", &self.root, error))
    }
    /// An empty one when there is none.
    pub fn open_list(&self) -> Result<OpenList> {
        Ok(read(&self.root.join(OPEN_LIST), RECORD_CAP, false)?
            .unwrap_or_else(|| OpenList { schema_version: 1, ..OpenList::default() }))
    }
    /// `held`: `LockName::OpenList`, from before the list was read.
    pub fn set_open_list(&self, list: &OpenList, _held: &Lock) -> Result<()> {
        self.make_root()?;
        write(&self.root.join(OPEN_LIST), RECORD_CAP, list)
    }
}

/// The text of a machine-id file without its line end, which `Home::new` wants.
fn machine_id(path: &Path) -> Result<Option<String>> {
    let unusable = |why: String| Failure::new("operationFailed", format!("cannot read {}: {why}", path.display()));
    let text = match fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        text => text.map_err(|error| unusable(error.to_string()))?,
    };
    let text = String::from_utf8(text).ok().filter(|text| !text.contains('\0'));
    let text = text.ok_or_else(|| unusable("it is no text".into()))?;
    let id = text.trim_end_matches(['\r', '\n']);
    Ok((!id.is_empty()).then(|| id.to_owned()))
}

/// A file that is not private is damaged; anything else is the disk's or the
/// user's rights, and says nothing about the record.
fn failed(doing: &str, path: &Path, error: io::Error) -> Failure {
    let code = if error.kind() == io::ErrorKind::InvalidData { "recordInvalid" } else { "operationFailed" };
    Failure::new(code, format!("cannot {doing} {}: {error}", path.display()))
}
fn why(error: &policy::Error) -> String {
    match error {
        policy::Error::Invalid(reason) | policy::Error::NotStorable(reason) | policy::Error::DockerVm(reason) => {
            reason.clone()
        }
        policy::Error::NoMemory => "out of memory".into(),
    }
}
/// Whatever it is, readable or not.
fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(false),
        found => found.map(|_| true),
    }
}

/// JSON in which no object has a member twice. A map of serde keeps the last
/// one silently, and only a struct refuses it.
struct Unique;
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: de::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        deserializer.deserialize_any(Self)
    }
}
impl<'de> de::Visitor<'de> for Unique {
    type Value = Self;
    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("JSON")
    }
    fn visit_bool<E>(self, _: bool) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_i64<E>(self, _: i64) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_u64<E>(self, _: u64) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_f64<E>(self, _: f64) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_str<E>(self, _: &str) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_unit<E>(self) -> std::result::Result<Self, E> {
        Ok(self)
    }
    fn visit_seq<A: de::SeqAccess<'de>>(self, mut list: A) -> std::result::Result<Self, A::Error> {
        while list.next_element::<Self>()?.is_some() {}
        Ok(self)
    }
    fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self, A::Error> {
        let mut names = BTreeSet::new();
        while let Some(name) = map.next_key::<String>()? {
            if !names.insert(name) {
                return Err(de::Error::custom("a member is there twice"));
            }
            map.next_value::<Self>()?;
        }
        Ok(self)
    }
}

/// `Ok(None)`: absent. `bare`: `T` is a map with no place for the version.
fn read<T: de::DeserializeOwned>(path: &Path, cap: usize, bare: bool) -> Result<Option<T>> {
    let Some(bytes) = private_files::read(path, cap).map_err(|error| failed("read", path, error))? else {
        return Ok(None);
    };
    let damaged = |why: String| Failure::new("recordInvalid", format!("{} is damaged: {why}", path.display()));
    // The text of serde quotes what it found, which can be a secret.
    let place = |error: serde_json::Error| damaged(format!("line {}, column {}", error.line(), error.column()));
    serde_json::from_slice::<Unique>(&bytes).map_err(place)?;
    let mut value: Value = serde_json::from_slice(&bytes).map_err(place)?;
    if value["schemaVersion"] != 1 {
        return Err(damaged("its schemaVersion is not 1".into()));
    }
    if let Some(members) = value.as_object_mut().filter(|_| bare) {
        members.remove("schemaVersion");
        return T::deserialize(value).map(Some).map_err(|_| damaged("a value is no text".into()));
    }
    serde_json::from_slice(&bytes).map(Some).map_err(place)
}
fn write<T: Serialize>(path: &Path, cap: usize, value: &T) -> Result<()> {
    let cannot = |why: &str| Failure::new("operationFailed", format!("cannot write {}: {why}", path.display()));
    let mut value = serde_json::to_value(value).map_err(|_| cannot("it is no JSON"))?;
    value.as_object_mut().ok_or_else(|| cannot("it is no object"))?.insert("schemaVersion".into(), 1.into());
    let text = value.to_string();
    // `read` would refuse it.
    if text.len() > cap {
        return Err(cannot(&format!("it has more than {cap} bytes")));
    }
    private_files::replace(path, text.as_bytes()).map_err(|error| failed("write", path, error))
}
/// .service-host.json
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OpenList {
    pub schema_version: u32,
    pub boot: String,
    pub session: Option<String>,
    pub open: BTreeMap<String, Opened>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Opened {
    /// Set by `vm stop <distribution>`, cleared by a connection or `vm start`.
    pub do_not_wake: bool,
}

/// The records of one service. Each has one writer at a time, by the locks of
/// [`LockName`]. Holdings and operation.json have several, and so only
/// `update_holdings` and `update_operation`.
#[derive(Clone, Copy)]
pub struct Service<'a> {
    pub store: &'a Store,
    pub name: &'a str,
}
/// Each but the last as the type of its name; `Admission` as a map of texts,
/// the variables of `admission::Settings`.
pub enum Record {
    On,
    Start,
    Replacement,
    Answered,
    Outcome,
    Admission,
}
impl Record {
    fn file(&self) -> (&'static str, usize) {
        match self {
            Self::On => ("service-on.json", RECORD_CAP),
            Self::Start => ("service-start.json", RECORD_CAP),
            Self::Replacement => ("service-replacement.json", REPLACEMENT_CAP),
            Self::Answered => ("service-answered.json", RECORD_CAP),
            Self::Outcome => ("service-result.json", RECORD_CAP),
            Self::Admission => ("service-admission.json", RECORD_CAP),
        }
    }
}
impl Service<'_> {
    /// The name is one that `Store::service` accepts.
    pub fn names(&self) -> Names<'_> {
        self.store.home.service(self.name).expect("the name of a service")
    }
    pub fn dir(&self) -> PathBuf {
        self.store.root.join(self.name)
    }
    fn replace(&self, path: &Path, cap: usize, value: &impl Serialize) -> Result<()> {
        self.store.make_root()?;
        write(path, cap, value)
    }
    pub fn read<T: de::DeserializeOwned>(&self, record: Record) -> Result<Option<T>> {
        let (file, cap) = record.file();
        read(&self.dir().join(file), cap, matches!(record, Record::Admission))
    }
    pub fn write<T: Serialize>(&self, record: Record, value: &T) -> Result<()> {
        let (file, cap) = record.file();
        self.replace(&self.dir().join(file), cap, value)
    }
    /// service-engine.json as it is. For closing the address and for `vm
    /// status`, which both name units after `Holdings::home`.
    pub fn recorded(&self) -> Result<Option<Holdings>> {
        read(&self.dir().join(HOLDINGS), RECORD_CAP, false).map_err(|failure| {
            if failure.code == "recordInvalid" { self.of_no_use(&failure.message) } else { failure }
        })
    }
    /// That of a service that has none: it is written before anything is made
    /// and removed last, so that somebody else removed it. `Ok(None)`: it is
    /// there, or this is no service yet.
    pub fn lost_holdings(&self) -> Result<Option<Failure>> {
        let is_lost = (self.is_registered()? || self.is_deleted()?) && self.recorded()?.is_none();
        Ok(is_lost.then(|| self.no_holdings()))
    }
    pub fn no_holdings(&self) -> Failure {
        let what = "which tells the Docker Engine with its container and data";
        self.of_no_use(&format!("service-engine.json of service {} is gone, {what}", self.name))
    }
    /// Every command needs this record but the one that is named here.
    fn of_no_use(&self, why: &str) -> Failure {
        let out = format!("when it cannot be put back: vm delete --forget --profile {}", self.name);
        Failure::new("recordInvalid", format!("{why}; {out}"))
    }
    /// The same for everything that asks the engine or changes something:
    /// `recordInvalid` with both hashes when it was written for another user,
    /// home or machine-id (requirement 5.9). `Ok(None)`: no engine is recorded
    /// yet.
    pub fn holdings(&self) -> Result<Option<Holdings>> {
        let holdings = self.recorded()?;
        let now = self.store.home.to_string();
        match &holdings {
            Some(there) if there.home != now => Err(self.of_no_use(&format!(
                "service {} was registered as {} and this is {now}: the user, the home folder or /etc/machine-id has changed",
                self.name, there.home
            ))),
            _ => Ok(holdings),
        }
    }
    /// Where its containers run: when service-engine.json does not tell, as its
    /// last start has written it down. `Ok(None)`: no engine is recorded yet.
    pub fn place(&self) -> Result<Option<Place>> {
        let lost = match self.lost_holdings().and_then(|lost| Ok((lost, self.holdings()?))) {
            Ok((None, holdings)) => return Ok(holdings.map(|holdings| holdings.place)),
            Ok((Some(lost), _)) | Err(lost) => lost,
        };
        self.read::<On>(Record::On).ok().flatten().map(|on| Some(on.place)).ok_or(lost)
    }
    /// Reads again, changes and writes under `LockName::Records`, held for this
    /// call only (innermost, waits at most 5 s). The change must set members
    /// and not put back what the caller read earlier. Compares as `holdings`;
    /// none to change is a failure.
    pub fn update_holdings(&self, change: impl FnOnce(&mut Holdings)) -> Result<Holdings> {
        let _records = self.store.records(self.name)?;
        let mut holdings = self
            .holdings()?
            .ok_or_else(|| self.no_holdings())?;
        change(&mut holdings);
        self.replace(&self.dir().join(HOLDINGS), RECORD_CAP, &holdings)?;
        Ok(holdings)
    }
    /// In place of what is there, so only for a service that has nothing in an
    /// engine but the volume of a `vm delete`. Registration lock held.
    pub fn set_first_holdings(&self, holdings: &Holdings) -> Result<()> {
        let _records = self.store.records(self.name)?;
        self.replace(&self.dir().join(HOLDINGS), RECORD_CAP, holdings)
    }
    /// Absent is success.
    pub fn remove(&self, record: Record) -> Result<()> {
        self.remove_file(record.file().0)
    }
    fn remove_file(&self, file: &str) -> Result<()> {
        let path = self.dir().join(file);
        private_files::remove(&path).map_err(|error| failed("remove", &path, error))
    }
    /// operation.json; absent or damaged gives an empty one. It is a report.
    pub fn operation(&self) -> Operation {
        read(&self.dir().join(OPERATION), RECORD_CAP, false).ok().flatten().unwrap_or_default()
    }
    /// As `update_holdings`. Sets `time_ms`; replaces a damaged one. Of a service
    /// whose folder is gone nothing is reported, which would make it again.
    pub fn update_operation(&self, change: impl FnOnce(&mut Operation)) -> Result<()> {
        let _records = self.store.records(self.name)?;
        if !self.dir().is_dir() {
            return Ok(());
        }
        let mut operation = self.operation();
        change(&mut operation);
        operation.time_ms = clock::wall_ms();
        self.replace(&self.dir().join(OPERATION), RECORD_CAP, &operation)
    }
    /// Whether another process, or another task of this one, replaces it now.
    pub fn is_being_replaced(&self) -> Result<bool> {
        // Until the look is over, see `Store::look`.
        let _looking = self.store.records(self.name)?;
        let lock = self.store.take(&LockName::Replacing(self.name.to_owned()))?;
        Ok(lock.is_none())
    }
    /// At READY, with the lifecycle lock held: `version` answered. Only while a
    /// replacement record exists, readable or not.
    pub fn note_answer(&self, version: &str) -> Result<()> {
        if self.has(Record::Replacement.file().0)? {
            self.write(Record::Answered, &Answered { schema_version: 1, version: version.to_owned() })?;
        }
        Ok(())
    }
    /// Whether a file has the name of one of its records, whatever is in it.
    pub fn has_a_record(&self) -> bool {
        let records = [
            Record::On, Record::Start, Record::Replacement, Record::Answered, Record::Outcome, Record::Admission,
        ];
        let mut names = records.iter().map(|record| record.file().0).chain([HOLDINGS]);
        names.any(|name| self.has(name).unwrap_or(false))
    }
    fn has(&self, file: &str) -> Result<bool> {
        let path = self.dir().join(file);
        exists(&path).map_err(|error| failed("read", &path, error))
    }
    /// Ends a replacement whose config.yaml has answered since, in whatever way
    /// it was woken: it is the last version that answered now. The record goes
    /// first and the note after it. Gives the record that is left. Registration
    /// lock held. What only that record named is for `objects::sweep`.
    pub fn settle(&self) -> Result<Option<Replacement>> {
        let left = self.unsettled()?;
        if left.is_none() {
            self.forget_replacement()?;
        }
        Ok(left)
    }
    /// The record that `settle` would give, without a lock and without a change.
    /// A note that cannot be read says that nothing has answered, and one beside
    /// no record says nothing.
    pub fn unsettled(&self) -> Result<Option<Replacement>> {
        let Some(record) = self.read::<Replacement>(Record::Replacement)? else { return Ok(None) };
        let answered = self.read::<Answered>(Record::Answered).ok().flatten().map(|answered| answered.version);
        let is_left = answered.is_none() || answered != self.version()?;
        Ok(is_left.then_some(record))
    }
    /// It has answered or is undone. In this order: a note without a record says
    /// nothing, while a record whose note is gone would lead back too far.
    pub fn forget_replacement(&self) -> Result<()> {
        self.remove(Record::Replacement)?;
        self.remove(Record::Answered)
    }
    /// SHA-256 of config.yaml, also of one that cannot be parsed.
    pub fn version(&self) -> Result<Option<String>> {
        Ok(self.config_bytes()?.map(|bytes| version(&bytes)))
    }
    /// The bytes of config.yaml, to put them back.
    pub fn config(&self) -> Result<Option<String>> {
        let text = self.config_bytes()?.map(String::from_utf8).transpose();
        text.map_err(|_| self.damaged("it is not UTF-8"))
    }
    fn config_bytes(&self) -> Result<Option<Vec<u8>>> {
        let path = self.dir().join(CONFIG);
        private_files::read(&path, TEXT_CAP).map_err(|error| failed("read", &path, error))
    }
    /// Lifecycle lock held, unless no config.yaml is there yet. After a failure the
    /// one of before is there: what is swept next goes by it.
    pub fn set_config(&self, text: &str) -> Result<()> {
        self.set_config_by(text, private_files::replace)
    }
    /// `replace` can fail when the new file is in its place already and only the
    /// folder was not synced.
    fn set_config_by(&self, text: &str, replace: impl Fn(&Path, &[u8]) -> io::Result<()>) -> Result<()> {
        let path = self.dir().join(CONFIG);
        self.store.make_root()?;
        let before = self.config_bytes();
        replace(&path, text.as_bytes()).map_err(|error| {
            let failure = failed("write", &path, error);
            let is_back = || matches!((&before, self.config_bytes()), (Ok(before), Ok(now)) if *before == now);
            if !is_back() {
                // This can fail in the same way, with its file in place all the same.
                let _ = match &before {
                    Ok(Some(before)) => replace(&path, before),
                    Ok(None) => private_files::remove(&path),
                    Err(_) => Ok(()),
                };
            }
            if is_back() {
                return failure;
            }
            Failure { code: "outcomeUnknown".into(), message: format!("{}; it may have its new contents", failure.message), ..failure }
        })
    }
    /// Whether it has a config.yaml, readable or not, and is not deleted: what
    /// has to be so for every command but a registration and `vm delete`.
    pub fn is_registered(&self) -> Result<bool> {
        Ok(self.has(CONFIG)? && !self.has(DELETED)?)
    }
    /// What `vm delete` leaves: the folder of a service and its volume.
    pub fn is_deleted(&self) -> Result<bool> {
        self.has(DELETED)
    }
    /// The whole folder, with the definition, all records and the logs. Absent is
    /// success. config.yaml goes first, so that what an interruption leaves is no
    /// service, and service-engine.json last, so that the next `vm delete` knows
    /// the folder. Registration and lifecycle lock held.
    pub fn remove_all(&self) -> Result<()> {
        let dir = self.dir();
        let removed = || {
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    fs::remove_dir_all(entry.path())?;
                } else if entry.file_name() != HOLDINGS {
                    private_files::remove(&entry.path())?;
                }
            }
            private_files::remove(&dir.join(HOLDINGS))?;
            fs::remove_dir(&dir)
        };
        self.remove_file(CONFIG)?;
        match removed() {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(failed("remove", &dir, error)),
            _ => Ok(()),
        }
    }
    /// What `vm delete` does not keep: all that is about a run or a replacement.
    pub fn forget_run(&self) -> Result<()> {
        self.forget_replacement()?;
        [Record::On, Record::Start, Record::Outcome].into_iter().try_for_each(|record| self.remove(record))
    }
    /// The marker of `vm delete`: the first record that a deletion writes, and
    /// the last one that goes when the service is registered again.
    pub fn set_deleted(&self, deleted: bool) -> Result<()> {
        if !deleted {
            return self.remove_file(DELETED);
        }
        let path = self.dir().join(DELETED);
        self.store.make_root()?;
        private_files::replace(&path, b"").map_err(|error| failed("write", &path, error))
    }
    /// config.yaml. `Ok(None)`: not registered (absent or marked deleted).
    pub fn definition(&self) -> Result<Option<Definition>> {
        Ok(self.stored()?.map(|(definition, _)| definition))
    }
    pub fn spec(&self) -> Result<Option<Spec>> {
        let Some((definition, version)) = self.stored()? else { return Ok(None) };
        Ok(Some(Spec { version, ..spec::spec(&definition)? }))
    }
    /// The definition and the version of the very bytes that it was read from.
    pub fn stored(&self) -> Result<Option<(Definition, String)>> {
        if !self.is_registered()? {
            return Ok(None);
        }
        let Some(bytes) = self.config_bytes()? else { return Ok(None) };
        let host = match self.store.system {
            System::Linux => Host::Posix,
            System::Windows => Host::Windows,
        };
        let definition =
            Definition::parse_stored(host, self.name, &bytes).map_err(|error| self.damaged(&why(&error)))?;
        Ok(Some((definition, version(&bytes))))
    }
    fn damaged(&self, why: &str) -> Failure {
        Failure::new("configurationInvalid", format!("{}: {why}", self.dir().join(CONFIG).display()))
    }
}
fn version(config: &[u8]) -> String {
    Sha256::digest(config).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A home of its own for one test, which goes with it.
#[cfg(test)]
pub struct TestHome {
    pub path: PathBuf,
    pub store: Arc<Store>,
}
#[cfg(test)]
impl TestHome {
    pub const CONFIG: &str = "kind: Service\nimage: {profile: default, reference: nginx}\nport: 80\n\
        listen: \"127.0.0.1:18080\"\nprotocol: http\nidleSeconds: 60\ncpus: 1\nmemoryMiB: 128\nrootGiB: 1\n\
        stored:\n  imageId: \"sha256:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff\"\n  \
        rootDisk: \"root-7.img\"\n";

    /// Short, for the sockets below it. `label` is of one test.
    pub fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("h-{label}-{}", std::process::id()));
        fs::create_dir(&path).unwrap();
        let store = Self::store_at(&path);
        Self { path: fs::canonicalize(path).unwrap(), store }
    }
    /// The same with the rules of Windows, on every system.
    pub fn of_windows(label: &str) -> Self {
        let mut home = Self::new(label);
        Arc::get_mut(&mut home.store).expect("just made").system = System::Windows;
        home
    }
    /// For a folder that the test makes and removes itself.
    pub fn store_at(home: &Path) -> Arc<Store> {
        Arc::new(Store::at(Some(home.into()), "1000", None).unwrap())
    }
    /// A registered service with holdings.
    pub fn add(&self, name: &str, config: &str) {
        let service = self.store.service(name).unwrap();
        service.set_config(config).unwrap();
        let holdings = Holdings {
            schema_version: 1,
            home: self.store.home.to_string(),
            place: Place::Unix("/no/such/docker.sock".into()),
            engine_id: "engine".into(),
            opener: None,
            volume: None,
            network_id: None,
            containers: BTreeMap::new(),
            built_images: Default::default(),
            root_disk_lost_ms: None,
            shared_kernel: None,
            isolation: None,
            not_applied: Vec::new(),
        };
        service.set_first_holdings(&holdings).unwrap();
    }
}
#[cfg(test)]
impl Drop for TestHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn code<T>(result: Result<T>) -> String {
        result.err().expect("a failure").code
    }

    fn replacement(previous: &str) -> Replacement {
        Replacement { schema_version: 1, previous_config: previous.to_owned(), was_stopped: false }
    }

    #[test]
    fn looking_makes_nothing() {
        let home = TestHome::new("look");
        assert!(home.store.services().unwrap().is_empty());
        home.store.set().unwrap();
        assert!(home.store.open_list().unwrap().open.is_empty());
        let web = home.store.service("web").unwrap();
        assert!(web.recorded().unwrap().is_none() && web.holdings().unwrap().is_none());
        assert!(web.definition().unwrap().is_none() && web.spec().unwrap().is_none());
        assert_eq!((web.version().unwrap(), web.config().unwrap()), (None, None));
        assert!(!web.is_registered().unwrap());
        assert_eq!(web.operation().time_ms, 0);
        assert!(web.read::<On>(Record::On).unwrap().is_none());
        assert!(!home.path.join(".hamn").exists());
    }

    #[test]
    fn a_home_is_an_absolute_folder_and_its_hash_is_there_before_the_state() {
        assert_eq!(code(Store::at(None, "1000", None)), "operationFailed");
        for unusable in ["", "relative", "/no/such/home/of/hamn"] {
            assert_eq!(code(Store::at(Some(unusable.into()), "1000", None)), "operationFailed", "{unusable:?}");
        }
        let home = TestHome::new("hash");
        let at = |user, machine| Store::at(Some(home.path.clone().into()), user, machine).unwrap().home.to_string();
        let before = at("1000", None);
        home.add("web", TestHome::CONFIG);
        assert_eq!(at("1000", None), before);
        assert_ne!(at("1001", None), before);
        assert_ne!(at("1000", Some("0123")), before);
    }

    #[cfg(unix)]
    #[test]
    fn a_home_behind_a_link_is_the_same_home() {
        let home = TestHome::new("link");
        let link = home.path.join("other");
        std::os::unix::fs::symlink(&home.path, &link).unwrap();
        let other = Store::at(Some(link.into()), "1000", None).unwrap();
        assert_eq!((other.home.to_string(), other.root), (home.store.home.to_string(), home.store.root.clone()));
    }

    #[test]
    fn a_missing_machine_id_is_none_and_an_unreadable_one_a_failure() {
        let home = TestHome::new("machine");
        let file = home.path.join("machine-id");
        assert_eq!(machine_id(&file).unwrap(), None);
        for (text, id) in [("", None), ("\n", None), ("0123\n", Some("0123")), ("0123", Some("0123"))] {
            fs::write(&file, text).unwrap();
            assert_eq!(machine_id(&file).unwrap().as_deref(), id, "{text:?}");
        }
        for bytes in [&b"\xff\n"[..], b"01\0"] {
            fs::write(&file, bytes).unwrap();
            assert_eq!(code(machine_id(&file)), "operationFailed");
        }
        assert_eq!(code(machine_id(&home.path)), "operationFailed");
    }

    /// Requirement 5.9: nothing that asks an engine works with the names of
    /// another home, and `vm stop` still learns them.
    #[test]
    fn other_home() {
        let home = TestHome::new("other");
        home.add("web", TestHome::CONFIG);
        let there = home.store.home.to_string();
        let moved = Store::at(Some(home.path.clone().into()), "1000", Some("another machine")).unwrap();
        let web = moved.service("web").unwrap();
        for failure in [web.holdings().err(), web.update_holdings(|_| panic!("changed")).err()] {
            let failure = failure.expect("a failure");
            assert_eq!(failure.code, "recordInvalid");
            assert!(failure.message.contains(&there) && failure.message.contains(&moved.home.to_string()));
        }
        assert_eq!(web.recorded().unwrap().unwrap().home, there);
        assert!(home.store.service("web").unwrap().holdings().unwrap().is_some());
    }

    #[test]
    fn a_name_that_is_no_service_is_refused_everywhere() {
        let home = TestHome::new("name");
        for name in ["", "..", "a/b", "a.b", ".locks", "cache"] {
            assert_eq!(code(home.store.service(name)), "invalidRequest", "{name:?}");
            assert_eq!(code(home.store.try_lock(LockName::Lifecycle(name.into()))), "invalidRequest", "{name:?}");
        }
        assert!(!home.path.join(".hamn").exists());
    }

    /// Windows ignores the case of a file name, and these stand for devices there
    /// in a path that is not one of the `\\?\` form.
    #[test]
    fn a_service_can_have_the_name_of_a_device() {
        let home = TestHome::new("device");
        let names = ["AUX", "COM1", "con", "nul", "prn"];
        for name in names {
            home.add(name, TestHome::CONFIG);
            let service = home.store.service(name).unwrap();
            service.write(Record::Replacement, &replacement(name)).unwrap();
            drop(home.store.try_lock(LockName::Lifecycle(name.into())).unwrap().expect("nobody has it"));
        }
        assert_eq!(home.store.services().unwrap(), names);
        for name in names {
            let service = home.store.service(name).unwrap();
            assert_eq!(service.definition().unwrap().unwrap().name(), name);
            assert_eq!(service.read::<Replacement>(Record::Replacement).unwrap().unwrap().previous_config, name);
            service.remove(Record::Replacement).unwrap();
            assert!(service.read::<Replacement>(Record::Replacement).unwrap().is_none());
            assert!(fs::metadata(service.dir().join(CONFIG)).unwrap().is_file());
        }
    }

    /// `vm stop --profile Web` would find the records of `web`, stop a container
    /// that is not there and call `web` stopped.
    #[test]
    fn on_windows_one_folder_has_one_name() {
        let home = TestHome::of_windows("case");
        home.add("web", TestHome::CONFIG);
        let linux = Store { root: home.store.root.clone(), home: home.store.home.clone(), system: System::Linux };
        let windows = &home.store;
        for name in ["Web", "WEB", "Cache", "cache"] {
            assert_eq!(code(windows.service(name)), "invalidRequest", "{name}");
        }
        assert!(windows.service("Web").err().unwrap().message.contains("that of web"));
        assert_eq!(windows.spelled("WEB").unwrap().as_deref(), Some("web"));
        assert!(windows.service("web").is_ok() && windows.service("webs").is_ok());
        assert_eq!(windows.services().unwrap(), ["web"]);
        assert!(linux.service("Web").is_ok());
    }

    #[test]
    fn the_list_has_every_folder_with_a_config_and_no_other() {
        let home = TestHome::new("list");
        for name in ["web", "db", "gone", "broken"] {
            home.add(name, TestHome::CONFIG);
        }
        home.store.service("gone").unwrap().set_deleted(true).unwrap();
        home.store.service("broken").unwrap().set_config("kind: Service\nport: x\n").unwrap();
        home.store.service("bare").unwrap().write(Record::Start, &Start { schema_version: 0, token: "t".into(), opens: false }).unwrap();
        fs::create_dir_all(home.store.root.join("cache")).unwrap();
        fs::write(home.store.root.join("cache").join(CONFIG), "").unwrap();
        fs::write(home.store.root.join("file"), "").unwrap();
        assert_eq!(home.store.services().unwrap(), ["broken", "db", "gone", "web"]);
        home.store.set().unwrap();
        assert_eq!(code(home.store.service("broken").unwrap().definition()), "configurationInvalid");
        assert!(home.store.service("broken").unwrap().is_registered().unwrap());
        assert!(home.store.service("gone").unwrap().definition().unwrap().is_none());
    }

    #[test]
    fn a_record_with_anything_unexpected_is_invalid_and_says_where_but_not_what() {
        let home = TestHome::new("strict");
        let web = home.store.service("web").unwrap();
        web.write(Record::Replacement, &replacement("")).unwrap();
        web.write(Record::Admission, &BTreeMap::from([("A".to_owned(), "1".to_owned())])).unwrap();
        let path = web.dir().join("service-replacement.json");
        let good = fs::read_to_string(&path).unwrap();
        assert!(web.read::<Replacement>(Record::Replacement).unwrap().is_some());
        let cases = [
            String::new(),
            "[]".into(),
            "null".into(),
            good[..good.len() - 1].to_owned(),
            format!("{good} x"),
            good.replacen('{', "{\"hunter2\":1,", 1),
            good.replacen('{', "{\"schemaVersion\":1,", 1),
            good.replace("\"schemaVersion\":1", "\"schemaVersion\":2"),
            good.replace("\"schemaVersion\":1", "\"schemaVersion\":\"1\""),
            good.replace("\"schemaVersion\":1", "\"schemaVersion\":1.0"),
            good.replace("\"schemaVersion\":1", "\"other\":1"),
            good.replacen("\"\"", "[\"hunter2\"]", 1),
        ];
        for text in cases {
            assert_ne!(text, good);
            private_files::replace(&path, text.as_bytes()).unwrap();
            let failure = web.read::<Replacement>(Record::Replacement).err().unwrap_or_else(|| panic!("{text}"));
            assert_eq!(failure.code, "recordInvalid", "{text}");
            assert!(failure.message.contains("service-replacement.json"), "{}", failure.message);
            assert!(!failure.message.contains("hunter2"), "{}", failure.message);
        }
        // serde alone would take the last one of two in a map.
        let path = web.dir().join("service-admission.json");
        for text in [
            r#"{"schemaVersion":1,"A":"1","A":"2"}"#,
            r#"{"schemaVersion":1,"A":1}"#,
            r#"{"A":"1"}"#,
        ] {
            private_files::replace(&path, text.as_bytes()).unwrap();
            assert_eq!(code(web.read::<BTreeMap<String, String>>(Record::Admission)), "recordInvalid", "{text}");
        }
    }

    #[test]
    fn a_written_record_has_the_version_and_reads_back() {
        let home = TestHome::new("back");
        let web = home.store.service("web").unwrap();
        web.write(Record::Start, &Start { schema_version: 0, token: "t".into(), opens: false }).unwrap();
        assert_eq!(web.read::<Start>(Record::Start).unwrap().unwrap().schema_version, 1);
        let limits = BTreeMap::from([("HAMN_MEMORY".to_owned(), "1".to_owned())]);
        web.write(Record::Admission, &limits).unwrap();
        let text = fs::read_to_string(web.dir().join("service-admission.json")).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["schemaVersion"], 1);
        assert_eq!(web.read::<BTreeMap<String, String>>(Record::Admission).unwrap(), Some(limits));
        web.remove(Record::Admission).unwrap();
        web.remove(Record::Admission).unwrap();
        assert!(web.read::<BTreeMap<String, String>>(Record::Admission).unwrap().is_none());
        home.store.service("none").unwrap().remove(Record::On).unwrap();
    }

    /// The longest config.yaml fits, whatever it consists of.
    #[test]
    fn a_replacement_holds_the_longest_config_and_no_record_is_written_that_cannot_be_read() {
        let home = TestHome::new("cap");
        let web = home.store.service("web").unwrap();
        let longest = replacement(&"\"".repeat(TEXT_CAP));
        web.write(Record::Replacement, &longest).unwrap();
        assert_eq!(web.read::<Replacement>(Record::Replacement).unwrap().unwrap().previous_config, longest.previous_config);
        let long = |length| BTreeMap::from([("A".to_owned(), "x".repeat(length))]);
        web.write(Record::Admission, &long(10)).unwrap();
        assert_eq!(code(web.write(Record::Admission, &long(RECORD_CAP))), "operationFailed");
        assert_eq!(web.read::<BTreeMap<String, String>>(Record::Admission).unwrap(), Some(long(10)));
    }

    #[cfg(unix)]
    #[test]
    fn a_record_that_others_can_write_or_a_link_is_not_believed() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let home = TestHome::new("private");
        home.add("web", TestHome::CONFIG);
        let web = home.store.service("web").unwrap();
        assert_eq!(fs::metadata(&home.store.root).unwrap().permissions().mode() & 0o777, 0o700);
        let path = web.dir().join(HOLDINGS);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(code(web.holdings()), "recordInvalid");
        fs::rename(&path, home.path.join("elsewhere")).unwrap();
        fs::set_permissions(home.path.join("elsewhere"), fs::Permissions::from_mode(0o600)).unwrap();
        symlink(home.path.join("elsewhere"), &path).unwrap();
        assert!(web.holdings().is_err());
    }

    #[test]
    fn holdings_are_changed_in_place_and_by_all_that_change_them() {
        let home = TestHome::new("both");
        let web = home.store.service("web").unwrap();
        assert_eq!(code(web.update_holdings(|_| panic!("changed"))), "recordInvalid");
        home.add("web", TestHome::CONFIG);
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let web = &web;
                scope.spawn(move || {
                    for turn in 0..10 {
                        web.update_operation(|now| {
                            let mut seen: Vec<String> = now.phase.split_terminator(',').map(str::to_owned).collect();
                            seen.push(format!("{worker}.{turn}"));
                            now.phase = seen.join(",");
                        })
                        .unwrap();
                    }
                });
            }
        });
        let operation = web.operation();
        assert_eq!(operation.phase.split(',').collect::<BTreeSet<_>>().len(), 40);
        assert!(operation.time_ms > 0);
        fs::write(web.dir().join(OPERATION), "{").unwrap();
        assert_eq!(web.operation().phase, "");
        web.update_operation(|now| now.phase = "new".into()).unwrap();
        assert_eq!(web.operation().phase, "new");
    }

    #[tokio::test(start_paused = true)]
    async fn a_lock_is_waited_for_until_the_end_or_a_cancellation() {
        let home = TestHome::new("lock");
        let name = || LockName::Lifecycle("web".into());
        let never = CancellationToken::new();
        let held = home.store.lock(name(), Duration::ZERO, &never).await.unwrap();
        assert!(home.store.try_lock(name()).unwrap().is_none());
        // Others are not in its way.
        for other in [LockName::Lifecycle("db".into()), LockName::Registration, LockName::Host, LockName::OpenList] {
            assert!(home.store.try_lock(other).unwrap().is_some());
        }
        let start = tokio::time::Instant::now();
        let failure = home.store.lock(name(), Duration::from_secs(3), &never).await.err().unwrap();
        assert_eq!((failure.code.as_str(), start.elapsed().as_secs()), ("conflict", 3));
        assert!(failure.message.contains("web"));

        let cancel = CancellationToken::new();
        let start = tokio::time::Instant::now();
        let (waited, ()) = tokio::join!(home.store.lock(name(), Duration::from_secs(60), &cancel), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel.cancel();
        });
        assert_eq!((code(waited).as_str(), start.elapsed().as_secs()), ("cancelled", 1));
        assert_eq!(code(home.store.lock(LockName::Helper, Duration::ZERO, &cancel).await), "cancelled");

        let (waited, ()) = tokio::join!(home.store.lock(name(), Duration::from_secs(60), &never), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            drop(held);
        });
        waited.unwrap();
    }

    /// A look holds the lock for a moment as well. Neither another look nor a
    /// replacement that begins may take it for a replacement.
    #[test]
    fn who_only_looks_whether_it_is_replaced_is_never_taken_for_a_replacement() {
        let home = TestHome::new("replacing");
        let web = home.store.service("web").unwrap();
        let replacing = || home.store.try_lock(LockName::Replacing("web".into())).unwrap();
        let (end, looks, wrong) = (AtomicBool::new(false), AtomicUsize::new(0), AtomicUsize::new(0));
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while !end.load(Ordering::Relaxed) {
                        if web.is_being_replaced().unwrap() {
                            wrong.fetch_add(1, Ordering::Relaxed);
                        }
                        looks.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            let start = Instant::now();
            while looks.load(Ordering::Relaxed) < 200 && start.elapsed() < Duration::from_secs(20) {
                std::thread::yield_now();
            }
            end.store(true, Ordering::Relaxed);
        });
        assert!(looks.load(Ordering::Relaxed) >= 200);
        assert_eq!(wrong.load(Ordering::Relaxed), 0);

        let held = replacing().expect("nobody replaces it");
        assert!(web.is_being_replaced().unwrap());
        assert!(replacing().is_none());
        drop(held);
        assert!(!web.is_being_replaced().unwrap());
        assert!(!home.store.service("db").unwrap().is_being_replaced().unwrap());
    }

    #[test]
    fn a_replacement_is_settled_by_the_answer_of_the_config_that_is_there() {
        let home = TestHome::new("settle");
        home.add("web", TestHome::CONFIG);
        let web = home.store.service("web").unwrap();
        let now = web.version().unwrap().unwrap();
        let note = || web.read::<Answered>(Record::Answered).unwrap().map(|answered| answered.version);

        // No replacement: a note says nothing, and one that is there goes.
        web.note_answer(&now).unwrap();
        assert_eq!(note(), None);
        web.write(Record::Answered, &Answered { schema_version: 1, version: now.clone() }).unwrap();
        assert!(web.settle().unwrap().is_none());
        assert_eq!(note(), None);

        web.write(Record::Replacement, &replacement("")).unwrap();
        assert!(web.settle().unwrap().is_some());
        web.note_answer("of the version before").unwrap();
        assert!(web.settle().unwrap().is_some());
        web.note_answer(&now).unwrap();
        assert!(web.settle().unwrap().is_none());
        assert_eq!(note(), None);
        assert!(web.read::<Replacement>(Record::Replacement).unwrap().is_none());

        // A damaged record is there, so its answer is noted.
        private_files::replace(&web.dir().join("service-replacement.json"), b"{").unwrap();
        web.note_answer(&now).unwrap();
        assert_eq!(note().as_deref(), Some(now.as_str()));
        assert_eq!(code(web.settle()), "recordInvalid");
        web.forget_replacement().unwrap();
        assert!(web.settle().unwrap().is_none());
    }

    #[test]
    fn a_version_is_the_sha256_of_the_bytes_that_the_spec_was_read_from() {
        let home = TestHome::new("version");
        let web = home.store.service("web").unwrap();
        // The digest of `abc` in FIPS 180-2, appendix B.1.
        web.set_config("abc").unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        assert_eq!(web.version().unwrap().as_deref(), Some(abc));
        assert_eq!(code(web.spec()), "configurationInvalid");
        web.set_config(TestHome::CONFIG).unwrap();
        assert_eq!(web.config().unwrap().as_deref(), Some(TestHome::CONFIG));
        let spec = web.spec().unwrap().unwrap();
        assert_eq!((Some(spec.version), spec.idle_ms), (web.version().unwrap(), 60_000));
        web.set_deleted(true).unwrap();
        assert!(web.spec().unwrap().is_none() && !web.is_registered().unwrap());
        web.set_deleted(false).unwrap();
        web.set_deleted(false).unwrap();
        assert!(web.is_registered().unwrap());
    }

    /// The folder cannot be synced on a full or broken disk, and then the new file
    /// has the name already.
    #[test]
    fn a_config_that_was_not_written_for_certain_gives_way_to_the_one_before() {
        let home = TestHome::new("half");
        home.add("web", TestHome::CONFIG);
        let web = home.store.service("web").unwrap();
        private_files::remove(&web.dir().join(CONFIG)).unwrap();
        let half = |path: &Path, bytes: &[u8]| {
            private_files::replace(path, bytes)?;
            Err(io::Error::other("no space for the folder"))
        };
        let failure = web.set_config_by("one", half).unwrap_err();
        assert!(failure.message.contains("no space for the folder"), "{}", failure.message);
        assert_eq!(web.config().unwrap(), None);
        web.set_config("one").unwrap();
        assert_eq!(code(web.set_config_by("two", half)), "operationFailed");
        assert_eq!(web.config().unwrap().as_deref(), Some("one"));
        // Nothing can be put back any more.
        let writes = AtomicUsize::new(0);
        let once = |path: &Path, bytes: &[u8]| match writes.fetch_add(1, Ordering::Relaxed) {
            0 => half(path, bytes),
            _ => Err(io::Error::other("read-only")),
        };
        assert_eq!(code(web.set_config_by("two", once)), "outcomeUnknown");
        assert_eq!(web.config().unwrap().as_deref(), Some("two"));
    }

    #[test]
    fn the_list_of_open_services_reads_back() {
        let home = TestHome::new("open");
        let held = home.store.try_lock(LockName::OpenList).unwrap().unwrap();
        let mut list = home.store.open_list().unwrap();
        list.open.insert("web".into(), Opened { do_not_wake: true });
        list.boot = "1".into();
        home.store.set_open_list(&list, &held).unwrap();
        let back = home.store.open_list().unwrap();
        assert!(back.open["web"].do_not_wake && back.boot == "1" && back.schema_version == 1);
    }
}
