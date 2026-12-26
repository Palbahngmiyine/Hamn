//! The names and labels of what Hamn creates in an engine, and which of it is
//! ours (requirements.md 13.18, design.md 17.2 and 17.8).
//!
//! Several users, homes and systems can share one engine. Everything carries
//! the hash of its home, and Hamn only finds, stops or removes what has its
//! own: [`Home::owned`] asks the labels, and the name or the recorded ID. Only
//! the sum of memory goes by the labels alone, see [`Home::counted`], since a
//! copy that the user runs has its memory too.
//!
//! The parts of a name are joined with `.`, which no service name holds:
//! with `-`, a helper of `web` could be named like a container of `web-inner`.
#![cfg_attr(not(test), allow(dead_code, reason = "tasks 15 and 16 use it"))]
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fmt};

/// On every object of every home.
pub const LABEL_HOME: &str = "dev.hamn.home";
const LABEL_SERVICE: &str = "dev.hamn.service";
const LABEL_ROLE: &str = "dev.hamn.role";
const LABEL_NUMBER: &str = "dev.hamn.number";
/// The random value of a data volume, which Hamn's record holds as well.
pub const LABEL_VOLUME: &str = "dev.hamn.volume";

/// The most bytes of the name of a service, as in the C parser.
const SERVICE_MAX: usize = 63;
const NUMBER_MAX: usize = 64;

fn made_of(text: &str, max: usize, also: &str) -> bool {
    (1..=max).contains(&text.len())
        && text.chars().all(|character| character.is_ascii_alphanumeric() || also.contains(character))
}

/// The hash of a user, a home and a computer: 16 hex digits. It decides what is removed,
/// so it is twice as long as the one in the launchd names of macOS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Home(String);

impl Home {
    /// `user` is the number of the user or, on Windows, the SID. `home` is the
    /// path of Hamn's home as the system resolves it, links followed: two
    /// spellings would be two homes. `machine_id` is the text of
    /// /etc/machine-id without its line end, `None` where there is none: two
    /// WSL distributions on one Docker Desktop can have the same user number
    /// and the same home. None of the three holds a NUL.
    pub fn new(user: &str, home: &[u8], machine_id: Option<&str>) -> Self {
        let mut hash = Sha256::new().chain_update(user).chain_update([0]).chain_update(home);
        if let Some(id) = machine_id {
            hash = hash.chain_update([0]).chain_update(id);
        }
        Self(hash.finalize()[..8].iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// The names of one service. `None` for a name that no definition can
    /// have, since one with a dot could mean another service.
    pub fn service<'a>(&'a self, name: &'a str) -> Option<Names<'a>> {
        made_of(name, SERVICE_MAX, "-_").then_some(Names { home: self, service: name })
    }

    /// `name=value` of the label that everything of this home has: the filter
    /// for a list, whose entries [`Home::owned`] still has to know.
    pub fn label(&self) -> String {
        format!("{LABEL_HOME}={self}")
    }

    /// Where the helper image has its tag of this home, `hamn-helper/<home>`. An
    /// engine removes an image with its last tag: with one of its own no home can
    /// take the image away from another.
    pub fn helper_repository(&self) -> String {
        format!("hamn-helper/{self}")
    }

    /// What something in the engine is. `None` when it is not ours, and then it
    /// must not be touched. `recorded`: its ID is the one that Hamn wrote down
    /// when it made this container; always false for what is no container.
    ///
    /// The labels alone do not prove it. `docker commit` copies the labels of a
    /// container into an image, and whatever the user runs from that image has
    /// them too, but neither the name nor the ID. A service container that the
    /// user renamed still has its ID. Helpers have no record and go by the
    /// name. More labels than ours are fine: a container also has those of its
    /// image. The engine writes a `/` before a container's name.
    pub fn owned(&self, name: &str, labels: &BTreeMap<String, String>, recorded: bool) -> Option<(String, Object)> {
        let (service, object) = self.labelled(labels)?;
        // The hash in the name is compared here as well.
        let named = self.service(&service)?.name(&object) == name.strip_prefix('/').unwrap_or(name);
        (named || recorded && matches!(object, Object::Service(_))).then_some((service, object))
    }

    /// The service container that a running container is for the sum of memory
    /// (`accounting.rs`), which goes by the labels alone: they cannot change
    /// after it was created, while `docker rename` changes the name. `None` for
    /// a helper and for whatever lacks the labels of this home.
    ///
    /// Whatever the user runs from an image that `docker commit` made of a
    /// service has its labels too and counts as well. That can refuse a start
    /// and never lets one through. `recorded` as for [`Home::owned`].
    pub fn counted(&self, name: &str, labels: &BTreeMap<String, String>, recorded: bool) -> Option<Counted> {
        let (service, object) = self.labelled(labels)?;
        matches!(object, Object::Service(_)).then(|| Counted { owned: self.owned(name, labels, recorded).is_some(), service })
    }

    /// What the labels say, which is not enough to touch it.
    fn labelled(&self, labels: &BTreeMap<String, String>) -> Option<(String, Object)> {
        let label = |key| labels.get(key).map(String::as_str);
        let (service, role) = (label(LABEL_SERVICE)?, label(LABEL_ROLE)?);
        let object = match Object::WITHOUT_NUMBER.into_iter().find(|object| object.role() == role) {
            Some(object) => object,
            None => Some(Object::Service(Number::new(label(LABEL_NUMBER)?)?)).filter(|object| object.role() == role)?,
        };
        self.service(service)?;
        (label(LABEL_HOME)? == self.0).then(|| (service.to_owned(), object))
    }
}

impl fmt::Display for Home {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A running service container in the sum of memory, see [`Home::counted`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Counted {
    pub service: String,
    /// [`Home::owned`] knows it too, by its name or its recorded ID. Without
    /// that it counts and is neither stopped nor removed, not even by a start of
    /// its service.
    pub owned: bool,
}

/// The number of a service container, chosen before it is created: 1 to 64
/// letters, digits or `-`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Number(String);

impl Number {
    pub fn new(text: &str) -> Option<Self> {
        made_of(text, NUMBER_MAX, "-").then(|| Self(text.to_owned()))
    }

    /// A new one from random bytes.
    pub fn random(bytes: [u8; 8]) -> Self {
        Self(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// The text of `stored.rootDisk`: the form of macOS, where it names a
    /// file. Here no such file exists.
    pub fn root_disk(&self) -> String {
        format!("root-{}.img", self.0)
    }

    pub fn from_root_disk(text: &str) -> Option<Self> {
        Self::new(text.strip_prefix("root-")?.strip_suffix(".img")?)
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What Hamn creates for a service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Object {
    /// The container of the service itself, which holds its root disk. Never
    /// removed while the definition or a replacement record has its number.
    Service(Number),
    InnerHelper,
    OuterHelper,
    /// The helper that listens in the network of the service while the
    /// isolation is checked, and the one that connects to it.
    ProbeReceiver,
    ProbeSender,
    /// A helper that reads something of the engine's computer.
    ProbeReader,
    /// A network that exists only during a check.
    ProbeNetwork,
    Network,
    /// The volume of the data disk. It outlives the service.
    Volume,
}

impl Object {
    const WITHOUT_NUMBER: [Object; 8] = [
        Self::InnerHelper,
        Self::OuterHelper,
        Self::ProbeReceiver,
        Self::ProbeSender,
        Self::ProbeReader,
        Self::ProbeNetwork,
        Self::Network,
        Self::Volume,
    ];

    /// The part of the name and the value of the label.
    pub fn role(&self) -> &'static str {
        match self {
            Self::Service(_) => "service",
            Self::InnerHelper => "inner",
            Self::OuterHelper => "outer",
            Self::ProbeReceiver => "probe-receiver",
            Self::ProbeSender => "probe-sender",
            Self::ProbeReader => "probe-reader",
            Self::ProbeNetwork => "probe-network",
            Self::Network => "network",
            Self::Volume => "data",
        }
    }

    /// Whether it is there only for a check, so that whatever is found before
    /// the next one was left behind.
    pub fn is_probe(&self) -> bool {
        matches!(self, Self::ProbeReceiver | Self::ProbeSender | Self::ProbeReader | Self::ProbeNetwork)
    }
}

/// The names of one service, see [`Home::service`].
#[derive(Clone, Copy, Debug)]
pub struct Names<'a> {
    home: &'a Home,
    service: &'a str,
}

impl Names<'_> {
    /// `hamn.<home>.<service>.<role>`, for a service container with
    /// `.<number>` after it. The same each time, so a name finds what an
    /// interrupted command left.
    pub fn name(&self, object: &Object) -> String {
        let name = format!("hamn.{}.{}.{}", self.home, self.service, object.role());
        match object {
            Object::Service(number) => format!("{name}.{number}"),
            _ => name,
        }
    }

    /// The labels to create it with. They hold no setting of the service. A
    /// volume gets [`LABEL_VOLUME`] besides.
    pub fn labels(&self, object: &Object) -> BTreeMap<&'static str, String> {
        let mut labels = BTreeMap::from([
            (LABEL_HOME, self.home.to_string()),
            (LABEL_SERVICE, self.service.to_owned()),
            (LABEL_ROLE, object.role().to_owned()),
        ]);
        if let Object::Service(number) = object {
            labels.insert(LABEL_NUMBER, number.to_string());
        }
        labels
    }

    /// The tag that keeps a registered image: `hamn-service/<home>:<first 12
    /// digits of the ID>-<service>`. A repository cannot hold capital letters,
    /// which a service can, so the service is in the tag. `None` when
    /// `image_id` is not `sha256:` and 64 hex digits.
    pub fn image_tag(&self, image_id: &str) -> Option<String> {
        let digits = image_id.strip_prefix("sha256:")?;
        let hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        (digits.len() == 64 && digits.bytes().all(hex))
            .then(|| format!("{}:{}-{}", self.image_repository(), &digits[..12], self.service))
    }
    /// Of the tags of every service of this home.
    pub fn image_repository(&self) -> String {
        format!("hamn-service/{}", self.home)
    }
    /// Whether `image_tag` makes this tag of some image.
    pub fn owns_image_tag(&self, tag: &str) -> bool {
        let rest = tag.strip_prefix(&self.image_repository()).and_then(|rest| rest.strip_prefix(':'));
        let service = rest.and_then(|rest| rest.split_at_checked(12)).and_then(|(_, rest)| rest.strip_prefix('-'));
        service == Some(self.service)
    }
}

#[cfg(test)]
mod tests {
    use super::{super::random::Random, *};

    fn home() -> Home {
        Home::new("1000", b"/home/me/.hamn", None)
    }

    fn all_objects() -> Vec<Object> {
        let mut objects = Object::WITHOUT_NUMBER.to_vec();
        objects.push(Object::Service(Number::new("4f1c-2").unwrap()));
        objects
    }

    fn owned_labels(names: &Names, object: &Object) -> BTreeMap<String, String> {
        names.labels(object).into_iter().map(|(key, value)| (key.to_owned(), value)).collect()
    }

    #[test]
    fn the_hash_depends_on_the_user_the_home_and_the_computer() {
        // printf '1000\0/home/me/.hamn' | shasum -a 256
        assert_eq!(home().to_string(), "70511332319cd4ca");
        // The same with '\0' and the ID of the computer after it.
        let id = "8c1f0f4a1b2c3d4e5f60718293a4b5c6";
        assert_eq!(Home::new("1000", b"/home/me/.hamn", Some(id)).to_string(), "62644d58b7b14677");
        let others = [
            Home::new("1001", b"/home/me/.hamn", None),
            Home::new("1000", b"/home/you/.hamn", None),
            Home::new("100", b"0/home/me/.hamn", None),
            Home::new("S-1-5-21-1-2-3-1001", br"\\?\C:\Users\me\.hamn", None),
            Home::new("1000", b"/home/me/\xff", None),
            Home::new("1000", b"/home/me/.hamn", Some(id)),
            Home::new("1000", b"/home/me/.hamn", Some(&id.replace('8', "9"))),
            Home::new("1000", format!("/home/me/.hamn{id}").as_bytes(), None),
        ];
        assert!(others.iter().all(|other| *other != home() && other.to_string().len() == 16));
    }

    #[test]
    fn the_filter_of_a_list_finds_every_object() {
        let home = home();
        let label = home.label();
        let (name, value) = label.split_once('=').unwrap();
        for object in all_objects() {
            assert_eq!(home.service("web").unwrap().labels(&object)[name], value, "{object:?}");
        }
    }

    #[test]
    fn names_and_labels_say_what_it_is() {
        let home = home();
        let names = home.service("Web-1_a").unwrap();
        let number = Object::Service(Number::random([0, 1, 2, 3, 4, 5, 0xfe, 0xff]));
        for (object, name) in [
            (&number, "service.000102030405feff"),
            (&Object::InnerHelper, "inner"),
            (&Object::OuterHelper, "outer"),
            (&Object::ProbeReceiver, "probe-receiver"),
            (&Object::ProbeSender, "probe-sender"),
            (&Object::ProbeReader, "probe-reader"),
            (&Object::ProbeNetwork, "probe-network"),
            (&Object::Network, "network"),
            (&Object::Volume, "data"),
        ] {
            assert_eq!(names.name(object), format!("hamn.{home}.Web-1_a.{name}"));
            assert_eq!(object.is_probe(), name.starts_with("probe-"));
        }
        assert_eq!(names.labels(&number), BTreeMap::from([
            ("dev.hamn.home", home.to_string()),
            ("dev.hamn.service", "Web-1_a".into()),
            ("dev.hamn.role", "service".into()),
            ("dev.hamn.number", "000102030405feff".into()),
        ]));
        assert_eq!(names.labels(&Object::Network).len(), 3);
    }

    /// Docker takes `[a-zA-Z0-9][a-zA-Z0-9_.-]+` for containers and volumes,
    /// and at most 128 characters in a tag.
    #[test]
    fn docker_accepts_the_longest_names() {
        let (home, service) = (home(), "S".repeat(63));
        let names = home.service(&service).unwrap();
        for object in all_objects().into_iter().chain([Object::Service(Number::new(&"n".repeat(64)).unwrap())]) {
            let name = names.name(&object);
            assert!(name.starts_with('h') && made_of(&name, 200, "_.-"), "{name}");
        }
        let id = format!("sha256:{}", "0123456789abcdef".repeat(4));
        let tag = names.image_tag(&id).unwrap();
        assert_eq!(tag, format!("hamn-service/{home}:0123456789ab-{service}"));
        assert!(tag.split_once(':').unwrap().1.len() <= 128);
        for bad in ["", "sha256:", &id[..70], &id.to_uppercase(), &id.replace('f', "g"), &id.replace("sha256:", ""), &format!("{id}0")] {
            assert_eq!(names.image_tag(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_name_that_no_definition_has_gets_no_names() {
        let home = home();
        for bad in ["", "web.inner", "a/b", "a b", "ä", "web\n", &"a".repeat(64)] {
            assert!(home.service(bad).is_none(), "{bad:?}");
        }
        for good in ["a", "-", "_", "service", "hamn", &"a".repeat(63)] {
            assert!(home.service(good).is_some(), "{good:?}");
        }
    }

    #[test]
    fn numbers_have_the_form_of_a_root_disk_and_back() {
        for text in ["0", "-", "a1b2c3d4", "A-z", &"9".repeat(64)] {
            let number = Number::new(text).unwrap();
            assert_eq!(number.root_disk(), format!("root-{text}.img"));
            assert_eq!(Number::from_root_disk(&number.root_disk()), Some(number));
        }
        for bad in ["", "root-.img", "root-a", "a.img", "root-a.b.img", "root-a/b.img", "Root-a.img", "root-a_b.img",
            "root-a.img\n", "data.img", "root-.img.img", &format!("root-{}.img", "9".repeat(65))] {
            assert_eq!(Number::from_root_disk(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn finds_what_is_ours_again() {
        let home = home();
        // Names that would meet if the parts were joined with "-".
        for service in ["web", "web-inner", "service", "network", "A_b"] {
            let names = home.service(service).unwrap();
            for object in all_objects() {
                let (name, mut labels) = (names.name(&object), owned_labels(&names, &object));
                labels.insert("maintainer".into(), "the image".into());
                labels.insert(LABEL_VOLUME.into(), "a random value".into());
                let expected = Some((service.to_owned(), object));
                assert_eq!(home.owned(&name, &labels, false), expected);
                assert_eq!(home.owned(&format!("/{name}"), &labels, false), expected);
            }
        }
    }

    #[test]
    fn what_is_not_ours_is_never_owned() {
        let (home, other) = (home(), Home::new("1000", b"/home/you/.hamn", None));
        let names = home.service("web").unwrap();
        for object in all_objects() {
            let (name, labels) = (names.name(&object), owned_labels(&names, &object));
            // Another home, by both and by one alone. A record does not make
            // up for the labels.
            let theirs = other.service("web").unwrap();
            for recorded in [false, true] {
                assert_eq!(other.owned(&name, &labels, recorded), None);
                assert_eq!(home.owned(&name, &owned_labels(&theirs, &object), recorded), None);
            }
            assert_eq!(home.owned(&theirs.name(&object), &labels, false), None);
            // A container from a committed image has the labels, not the name.
            for copy in ["/quirky_name", "", "/", "hamn", &format!("{name}.x.y"), &format!("//{name}"), &format!("{name}.")] {
                assert_eq!(home.owned(copy, &labels, false), None, "{copy}");
            }
            // Someone's container with our name but without one of the labels.
            for key in labels.keys() {
                let mut fewer = labels.clone();
                fewer.remove(key);
                assert_eq!(home.owned(&name, &fewer, false), None, "{key}");
                assert_eq!(home.owned(&name, &fewer, true), None, "{key}");
                fewer.insert(key.clone(), "x".into());
                assert_eq!(home.owned(&name, &fewer, false), None, "{key}");
            }
        }
        // The name of one role with the labels of another.
        let labels = owned_labels(&names, &Object::InnerHelper);
        assert_eq!(home.owned(&names.name(&Object::OuterHelper), &labels, false), None);
    }

    #[test]
    fn a_container_with_another_name_counts_and_is_ours_only_by_its_recorded_id() {
        let (home, other) = (home(), Home::new("1000", b"/home/you/.hamn", None));
        let names = home.service("web").unwrap();
        for object in all_objects() {
            let (name, mut labels) = (names.name(&object), owned_labels(&names, &object));
            labels.insert("maintainer".into(), "the image".into());
            let is_service = matches!(object, Object::Service(_));
            let counted = |owned| is_service.then(|| Counted { service: "web".into(), owned });
            assert_eq!(home.counted(&format!("/{name}"), &labels, false), counted(true));
            // A container from a committed image, or `docker rename`, where
            // the ID says that it is still the one that Hamn made.
            for renamed in ["/my-web", "/quirky_name", "", &format!("/{name}.old"), &other.service("web").unwrap().name(&object)] {
                assert_eq!(home.counted(renamed, &labels, false), counted(false), "{renamed}");
                assert_eq!(home.owned(renamed, &labels, false), None, "{renamed}");
                assert_eq!(home.counted(renamed, &labels, true), counted(true), "{renamed}");
                let ours = is_service.then(|| ("web".to_owned(), object.clone()));
                assert_eq!(home.owned(renamed, &labels, true), ours, "{renamed}");
            }
            // Our name gives nobody a place in the sum.
            assert_eq!(home.counted(&name, &BTreeMap::new(), false), None);
            assert_eq!(other.counted(&name, &labels, false), None);
            for key in names.labels(&object).into_keys() {
                let mut fewer = labels.clone();
                fewer.remove(key);
                assert_eq!(home.counted(&name, &fewer, false), None, "{key}");
                fewer.insert(key.into(), "x.x".into());
                assert_eq!(home.counted(&name, &fewer, false), None, "{key}");
            }
        }
    }

    /// Two different objects never share a name, whatever the services are
    /// called, and a changed name or label is someone else's.
    #[test]
    fn mutated_names_are_owned_only_when_they_still_agree() {
        let mut random = Random(20261223);
        let home = home();
        let mut found = 0;
        for _ in 0..50_000 {
            let service = *random.pick(&["web", "w", "web-inner"]);
            let names = home.service(service).unwrap();
            let object = random.pick(&all_objects()).clone();
            let name = String::from_utf8_lossy(&random.mutate(names.name(&object).as_bytes())).into_owned();
            let mut labels = owned_labels(&names, &object);
            if random.below(2) == 0 {
                let value = labels.values_mut().next().unwrap();
                *value = String::from_utf8_lossy(&random.mutate(value.as_bytes())).into_owned();
            }
            if let Some((service, object)) = home.owned(&name, &labels, false) {
                found += 1;
                let names = home.service(&service).unwrap();
                assert_eq!(name.strip_prefix('/').unwrap_or(&name), names.name(&object));
                assert_eq!(labels, owned_labels(&names, &object));
            }
        }
        assert!(found > 0);
    }
}
