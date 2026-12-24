//! What a definition says, as plain values. `policy::Definition` cannot be
//! shared between threads and asks for its settings by name; this is the only
//! file that knows those names.
use super::policy::{Definition, Listen, identity::Number, resources::Wanted};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    Http,
    Tcp,
}

/// Where the image of a definition comes from: exactly one is `Some`.
#[derive(Clone, Debug)]
pub struct Source {
    pub reference: Option<String>,
    pub build: Option<Build>,
}
/// `secrets` has names only.
#[derive(Clone, Debug)]
pub struct Build {
    pub context: std::path::PathBuf,
    pub dockerfile: std::path::PathBuf,
    pub args: Vec<(String, String)>,
    pub secrets: Vec<String>,
}

/// Holds the values of `env` and `secretEnv`: no Debug, no Serialize.
#[derive(Clone)]
pub struct Spec {
    pub name: String,
    /// SHA-256 of the config.yaml that it was read from, "" for a definition
    /// that is not stored. The number of the container is in that file.
    pub version: String,
    pub image_id: String,
    pub number: Number,
    pub port: u16,
    pub protocol: Protocol,
    pub listen: Option<Listen>,
    /// 0: never sleeps, as `policy::Event::idle_ms`.
    pub idle_ms: u64,
    pub at_login: bool,
    pub wanted: Wanted,
    pub data_mount: Option<String>,
    pub connects: Vec<String>,
    /// `NAME=value`, those of `secretEnv` last.
    pub env: Vec<String>,
    pub command: Vec<String>,
    pub args: Vec<String>,
}
/// Of a definition with its stored settings; a stored text that no version of
/// Hamn wrote is a `configurationInvalid` failure.
pub fn spec(_definition: &Definition) -> crate::model::Result<Spec> {
    todo!()
}
pub fn source(_definition: &Definition) -> Source {
    todo!()
}
