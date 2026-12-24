//! What a definition says, as plain values. `policy::Definition` cannot be
//! shared between threads and asks for its settings by name; this is the only
//! file that knows those names.
use super::policy::{Definition, Field, Listen, folders::DEFAULT_DOCKERFILE, identity::Number, resources::Wanted};
use crate::model::{Failure, Result};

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
    /// Names whose values no output of the build may show: those of `secrets` and
    /// of `secretEnv`.
    pub hidden: Vec<String>,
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

/// A setting by its key. One that C no longer has under this name is a mistake
/// in this file, which every test of it finds.
fn field(key: &str) -> Field {
    Field::named(key).unwrap_or_else(|| panic!("no setting {key}"))
}
fn text(definition: &Definition, key: &str) -> Option<String> {
    definition.string(field(key)).map(str::to_owned)
}
fn list(definition: &Definition, key: &str) -> Vec<String> {
    definition.entries(field(key)).map(|(_, value)| value.to_owned()).collect()
}

/// Of a definition with its stored settings; a stored text that no version of
/// Hamn wrote is a `configurationInvalid` failure.
pub fn spec(definition: &Definition) -> Result<Spec> {
    let invalid =
        |what: &str| Failure::new("configurationInvalid", format!("service {}: {what}", definition.name()));
    let number = |key| definition.number(field(key));
    // The parser refuses a definition without one of these or beyond its range.
    let required = |key| number(key).ok_or_else(|| invalid(&format!("{key} is missing")));
    let mut env: Vec<String> = definition
        .entries(field("env"))
        .filter_map(|(name, value)| Some(format!("{}={value}", name?)))
        .collect();
    for name in list(definition, "secretEnv") {
        let secret = definition.secret(&name).ok_or_else(|| invalid(&format!("no value is stored for {name}")))?;
        env.push(format!("{name}={}", secret.expose()));
    }
    let data_mount = text(definition, "data.mountPoint");
    Ok(Spec {
        name: definition.name().to_owned(),
        version: String::new(),
        image_id: text(definition, "stored.imageId").ok_or_else(|| invalid("no image is stored"))?,
        number: text(definition, "stored.rootDisk")
            .and_then(|disk| Number::from_root_disk(&disk))
            .ok_or_else(|| invalid("no container is stored"))?,
        port: u16::try_from(required("port")?).map_err(|_| invalid("port is no port"))?,
        protocol: match definition.string(field("protocol")) {
            Some("http") => Protocol::Http,
            // Absent only without `listen`: no client is there to get HTTP.
            _ => Protocol::Tcp,
        },
        listen: definition.listen(),
        idle_ms: u64::from(number("idleSeconds").unwrap_or(0)) * 1000,
        at_login: number("atLogin") == Some(1),
        wanted: Wanted {
            memory_mib: required("memoryMiB")?,
            cpus: required("cpus")?,
            has_data: data_mount.is_some(),
        },
        data_mount,
        connects: list(definition, "connects"),
        env,
        command: list(definition, "command"),
        args: list(definition, "args"),
    })
}

/// The values that no output may show: those of `secretEnv`, and those of
/// `image.build.secrets`, which only the environment of this process has.
pub fn secrets(definition: &Definition) -> Vec<Vec<u8>> {
    let stored = list(definition, "secretEnv").into_iter().filter_map(|name| Some(definition.secret(&name)?.expose().into()));
    let given = list(definition, "image.build.secrets").into_iter().filter_map(std::env::var_os);
    stored.chain(given.map(|value| value.into_encoded_bytes())).collect()
}

/// `image.build.context` and `dockerfile` as they are in the definition: in a
/// file relative to its folder, in config.yaml absolute.
pub fn source(definition: &Definition) -> Source {
    let build = text(definition, "image.build.context").map(|context| Build {
        context: context.into(),
        dockerfile: text(definition, "image.build.dockerfile").unwrap_or_else(|| DEFAULT_DOCKERFILE.into()).into(),
        args: definition
            .entries(field("image.build.args"))
            .filter_map(|(name, value)| Some((name?.to_owned(), value.to_owned())))
            .collect(),
        secrets: list(definition, "image.build.secrets"),
        hidden: ["image.build.secrets", "secretEnv"].iter().flat_map(|key| list(definition, key)).collect(),
    });
    Source { reference: text(definition, "image.reference"), build }
}

#[cfg(test)]
mod tests {
    use super::{super::policy::Host, *};

    /// Every setting has a value of its own, so that none can stand for another.
    const FULL: &str = r#"kind: Service
image:
  profile: "default"
  build:
    context: "/srv/web"
    dockerfile: "/srv/web/Dockerfile.web"
    args: {"MODE": "fast"}
    secrets: ["TOKEN"]
command: ["run"]
args: ["one", ""]
port: 8080
listen: "[::1]:18080"
protocol: tcp
idleSeconds: 15
cpus: 2
memoryMiB: 512
rootGiB: 4
data: {mountPoint: "/data", sizeGiB: 10}
connects: ["db", "queue"]
env: {"B": "2=x", "A": "é"}
secretEnv: ["KEY"]
atLogin: true
stored:
  imageId: "sha256:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
  rootDisk: "root-0a.img"
  secrets: {"KEY": "s\"3"}
"#;
    const SMALL: &str = r#"kind: Service
image: {profile: "default", reference: "nginx"}
port: 80
cpus: 1
memoryMiB: 128
rootGiB: 1
stored:
  imageId: "sha256:00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff"
  rootDisk: "root-7.img"
"#;

    fn stored(text: &str) -> Definition {
        Definition::parse_stored(Host::Posix, "web", text.as_bytes()).unwrap_or_else(|error| panic!("{error:?}"))
    }

    #[test]
    fn every_setting_of_a_full_definition_arrives() {
        let web = spec(&stored(FULL)).unwrap();
        assert_eq!((web.name.as_str(), web.version.as_str()), ("web", ""));
        assert_eq!(web.image_id, format!("sha256:{}", "00112233445566778899aabbccddeeff".repeat(2)));
        assert_eq!(web.number, Number::new("0a").unwrap());
        assert_eq!((web.port, web.protocol), (8080, Protocol::Tcp));
        assert_eq!(web.listen, Some(Listen { ipv6: true, port: 18080 }));
        assert_eq!((web.idle_ms, web.at_login), (15_000, true));
        assert_eq!((web.wanted.memory_mib, web.wanted.cpus, web.wanted.has_data), (512, 2, true));
        assert_eq!(web.data_mount.as_deref(), Some("/data"));
        assert_eq!(web.connects, ["db", "queue"]);
        assert_eq!(web.env, ["A=é", "B=2=x", "KEY=s\"3"]);
        assert_eq!((web.command, web.args), (vec!["run".to_owned()], vec!["one".to_owned(), String::new()]));

        let source = source(&stored(FULL));
        assert_eq!(source.reference, None);
        let build = source.build.unwrap();
        assert_eq!(build.context, std::path::Path::new("/srv/web"));
        assert_eq!(build.dockerfile, std::path::Path::new("/srv/web/Dockerfile.web"));
        assert_eq!((build.args, build.secrets), (vec![("MODE".into(), "fast".into())], vec!["TOKEN".into()]));
        assert_eq!(build.hidden, ["TOKEN", "KEY"]);
    }

    #[test]
    fn what_is_left_out_is_absent_and_never_sleeping_is_0() {
        let web = spec(&stored(SMALL)).unwrap();
        assert_eq!((web.port, web.listen, web.idle_ms, web.at_login), (80, None, 0, false));
        assert_eq!((web.wanted.has_data, web.data_mount), (false, None));
        assert!(web.connects.is_empty() && web.env.is_empty() && web.command.is_empty() && web.args.is_empty());
        let source = source(&stored(SMALL));
        assert_eq!(source.reference.as_deref(), Some("nginx"));
        assert!(source.build.is_none());
        let http = SMALL.replace("cpus: 1", "listen: 127.0.0.1:1\nprotocol: http\ncpus: 1");
        assert_eq!(spec(&stored(&http)).unwrap().protocol, Protocol::Http);
    }

    #[test]
    fn a_file_of_vm_apply_is_no_spec_until_its_image_and_container_are_stored() {
        let file = b"apiVersion: hamn/v1\nkind: Service\nmetadata: {name: web}\nspec:\n  image: {profile: default, build: {context: .}}\n  port: 80\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n";
        let mut definition = Definition::parse(Host::Posix, file).unwrap();
        assert_eq!(source(&definition).build.unwrap().dockerfile, std::path::Path::new("Dockerfile"));
        for (key, value) in [
            ("stored.imageId", format!("sha256:{}", "0".repeat(64))),
            ("stored.rootDisk", "root-1.img".into()),
        ] {
            let Err(failure) = spec(&definition) else { panic!("without {key}") };
            assert_eq!(failure.code, "configurationInvalid");
            assert!(failure.message.contains("service web: no "), "{}", failure.message);
            definition.set(field(key), &value).unwrap();
        }
        assert!(spec(&definition).is_ok());
    }
}
