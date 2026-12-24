//! ~/.hamn on Linux and Windows: where each record is, its form, and the
//! locks. Decides no order of writes: that is its callers',
//! except between the two files of one replacement.
//!
//! Every record is one JSON object with `schemaVersion: 1`, at most 64 KiB, in
//! a private file replaced as a whole. An unknown or repeated member, another
//! version or a wrong type is `recordInvalid` with the path, never a guess.
//! All calls block for the disk only, milliseconds.
use super::{
    policy::{
        Definition, Set,
        identity::{Home, Names},
        system::System,
    },
    spec::Spec,
};
use crate::{
    model::{Failure, Result},
    private_files::Lock,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};
use tokio_util::sync::CancellationToken;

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
    pub exit_code: Option<i64>,
    pub signal: Option<i32>,
    pub out_of_memory: Option<bool>,
    pub listening_ports: Option<Vec<u16>>,
    pub refusal: Option<serde_json::Value>,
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
    /// The life of the resident process. Never waited for.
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
}

impl Store {
    /// The home of this process (`platform::config_home`), its user and, on
    /// Linux, the /etc/machine-id. A missing home or user is not guessed:
    /// failure. A computer without a machine-id, or with an empty one, has none
    /// (requirement 13.18), and one that cannot be read is a failure.
    pub fn open() -> Result<Self> {
        todo!()
    }
    pub fn service<'a>(&'a self, _name: &'a str) -> Result<Service<'a>> {
        todo!()
    }
    /// Every directory with a config.yaml, sorted; each may be unreadable.
    pub fn services(&self) -> Result<Vec<String>> {
        todo!()
    }
    /// All of them for the checks of design 5.6 and for the targets of a start.
    /// A service that cannot be read is in it as such.
    pub fn set(&self) -> Result<Set> {
        todo!()
    }
    /// Waits by trying every 100 ms (awake time). `conflict` after `wait`,
    /// `cancelled` when `cancel` fires first.
    pub async fn lock(&self, _name: LockName, _wait: Duration, _cancel: &CancellationToken) -> Result<Lock> {
        todo!()
    }
    pub fn try_lock(&self, _name: LockName) -> Result<Option<Lock>> {
        todo!()
    }
    pub fn open_list(&self) -> Result<OpenList> {
        todo!()
    }
    pub fn set_open_list(&self, _list: &OpenList, _held: &Lock) -> Result<()> {
        todo!()
    }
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
pub enum Record {
    On,
    Start,
    Replacement,
    Answered,
    Outcome,
    Admission,
}
impl Service<'_> {
    pub fn names(&self) -> Names<'_> {
        todo!()
    }
    pub fn dir(&self) -> PathBuf {
        todo!()
    }
    pub fn read<T: serde::de::DeserializeOwned>(&self, _record: Record) -> Result<Option<T>> {
        todo!()
    }
    pub fn write<T: Serialize>(&self, _record: Record, _value: &T) -> Result<()> {
        todo!()
    }
    /// service-engine.json as it is. For closing the address and for `vm
    /// status`, which both name units after `Holdings::home`.
    pub fn recorded(&self) -> Result<Option<Holdings>> {
        todo!()
    }
    /// The same for everything that asks the engine or changes something:
    /// `recordInvalid` with both hashes when it was written for another user,
    /// home or machine-id (requirement 5.9). `Ok(None)`: no engine is recorded
    /// yet.
    pub fn holdings(&self) -> Result<Option<Holdings>> {
        let holdings = self.recorded()?;
        let now = self.store.home.to_string();
        match &holdings {
            Some(there) if there.home != now => Err(Failure::new(
                "recordInvalid",
                format!(
                    "service {} was registered as {} and this is {now}: the user, the home folder or /etc/machine-id has changed",
                    self.name, there.home
                ),
            )),
            _ => Ok(holdings),
        }
    }
    /// Reads again, changes and writes under `LockName::Records`, held for this
    /// call only (innermost, waits at most 5 s). The change must set members
    /// and not put back what the caller read earlier. Compares as `holdings`.
    pub fn update_holdings(&self, _change: impl FnOnce(&mut Holdings)) -> Result<Holdings> {
        todo!()
    }
    pub fn set_first_holdings(&self, _holdings: &Holdings) -> Result<()> {
        todo!()
    }
    /// Absent is success.
    pub fn remove(&self, _record: Record) -> Result<()> {
        todo!()
    }
    /// operation.json; absent or damaged gives an empty one. It is a report.
    pub fn operation(&self) -> Operation {
        todo!()
    }
    /// As `update_holdings`. Sets `time_ms`; replaces a damaged one.
    pub fn update_operation(&self, _change: impl FnOnce(&mut Operation)) -> Result<()> {
        todo!()
    }
    /// Whether another process, or another task of this one, replaces it now.
    pub fn is_being_replaced(&self) -> Result<bool> {
        Ok(self.store.try_lock(LockName::Replacing(self.name.to_owned()))?.is_none())
    }
    /// At READY, with the lifecycle lock held: `version` answered. Only while a
    /// replacement record exists, readable or not.
    pub fn note_answer(&self, _version: &str) -> Result<()> {
        todo!()
    }
    /// Ends a replacement whose config.yaml has answered since, in whatever way
    /// it was woken: it is the last version that answered now. The record goes
    /// first and the note after it. Gives the record that is left. Registration
    /// lock held. What only that record named is for `objects::sweep`.
    pub fn settle(&self) -> Result<Option<Replacement>> {
        let record = self.read::<Replacement>(Record::Replacement)?;
        let answered = self.read::<Answered>(Record::Answered)?.map(|answered| answered.version);
        if record.is_some() && (answered.is_none() || answered != self.version()?) {
            return Ok(record);
        }
        self.forget_replacement().map(|()| None)
    }
    /// It has answered or is undone. In this order: a note without a record says
    /// nothing, while a record whose note is gone would lead back too far.
    pub fn forget_replacement(&self) -> Result<()> {
        self.remove(Record::Replacement)?;
        self.remove(Record::Answered)
    }
    /// SHA-256 of config.yaml, also of one that cannot be parsed.
    pub fn version(&self) -> Result<Option<String>> {
        todo!()
    }
    /// The bytes of config.yaml, to put them back.
    pub fn config(&self) -> Result<Option<String>> {
        todo!()
    }
    pub fn set_config(&self, _text: &str) -> Result<()> {
        todo!()
    }
    /// config.yaml. `Ok(None)`: not registered (absent or marked deleted).
    pub fn definition(&self) -> Result<Option<Definition>> {
        todo!()
    }
    pub fn spec(&self) -> Result<Option<Spec>> {
        todo!()
    }
}
