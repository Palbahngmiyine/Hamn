//! What a changed definition means for the container that is there (design.md
//! 17.8, requirements.md 1.7 and 12.18).
#![cfg_attr(all(target_os = "macos", not(test)), allow(dead_code, reason = "services in an engine use it"))]

/// What has to be done. In this order: of several changed settings, the
/// largest one decides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Change {
    /// Nothing. The container is not touched.
    Same,
    /// The record and the open addresses follow the definition.
    RecordOnly,
    /// The limits of the stopped container change as well.
    Resources,
    /// A container cannot take the change. A new one replaces it, and what
    /// was written to the root disk is lost: say so.
    NewContainer,
    /// A data disk never changes its size.
    Refused,
}

/// What a setting asks for when it differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
    Always(Change),
    /// `data.sizeGiB` also differs when the data disk comes or goes, and that
    /// needs a new container. Between two sizes there is no way.
    DataSize,
    /// Never differs by itself (a mapping has no value), or differs in every
    /// new container and so means nothing (`stored.rootDisk`, its number).
    Nothing,
}

/// Every key of `service_fields` (host/service/definition.h). The image that
/// a container holds is `stored.imageId`, which differs whenever a build or a
/// reference gave another image; how the image is found or built is only a
/// record.
const CLASSES: [(&str, Class); 28] = {
    use Change::*;
    use Class::*;
    [
        ("image", Nothing),
        ("image.profile", Always(RecordOnly)),
        ("image.build", Nothing),
        ("image.build.context", Always(RecordOnly)),
        ("image.build.dockerfile", Always(RecordOnly)),
        ("image.build.args", Always(RecordOnly)),
        ("image.build.secrets", Always(RecordOnly)),
        ("image.reference", Always(RecordOnly)),
        ("command", Always(NewContainer)),
        ("args", Always(NewContainer)),
        ("port", Always(RecordOnly)),
        ("listen", Always(RecordOnly)),
        ("protocol", Always(RecordOnly)),
        ("idleSeconds", Always(RecordOnly)),
        ("cpus", Always(Resources)),
        ("memoryMiB", Always(Resources)),
        ("rootGiB", Always(NewContainer)),
        ("data", Nothing),
        ("data.mountPoint", Always(NewContainer)),
        ("data.sizeGiB", DataSize),
        ("connects", Always(NewContainer)),
        ("env", Always(NewContainer)),
        ("secretEnv", Always(NewContainer)),
        ("atLogin", Always(RecordOnly)),
        ("stored", Nothing),
        ("stored.imageId", Always(NewContainer)),
        ("stored.rootDisk", Nothing),
        ("stored.secrets", Always(NewContainer)),
    ]
};

/// Bits of settings that [`CLASSES`] does not know: a key was added to C and
/// not here. Nothing may be registered then, because doing too little would
/// go unnoticed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unclassified(pub u32);

/// What to do about the settings whose bits are set in `differing`, where
/// `index` gives the bit of a key and `data_in_both` says that both
/// definitions have a data disk.
///
/// Both definitions must be complete: with the image ID and the values of
/// `secretEnv` that the registration will store, since a new value alone needs
/// a new container. That a data volume of a deleted service has another size
/// cannot be seen here; the caller compares its record.
pub fn classify(
    differing: u32,
    index: impl Fn(&str) -> Option<u32>,
    data_in_both: bool,
) -> Result<Change, Unclassified> {
    let mut left = differing;
    let mut change = Change::Same;
    for (key, class) in CLASSES {
        let Some(bit) = index(key).and_then(|index| 1u32.checked_shl(index)) else {
            continue;
        };
        if differing & bit == 0 {
            continue;
        }
        left &= !bit;
        change = change.max(match class {
            Class::Always(change) => change,
            Class::DataSize if data_in_both => Change::Refused,
            Class::DataSize => Change::NewContainer,
            Class::Nothing => Change::Same,
        });
    }
    if left == 0 { Ok(change) } else { Err(Unclassified(left)) }
}

#[cfg(test)]
mod tests {
    use super::{super::{FIELDS, Field}, *};
    use Change::*;

    fn index(key: &str) -> Option<u32> {
        CLASSES.iter().position(|(known, _)| *known == key).map(|index| index as u32)
    }

    fn change(keys: &[&str], data_in_both: bool) -> Change {
        let bits = keys.iter().fold(0, |bits, key| bits | 1 << index(key).unwrap());
        classify(bits, index, data_in_both).unwrap()
    }

    /// The table of design.md 17.8, written out from there.
    #[test]
    fn each_setting_alone_does_what_the_design_says() {
        let table: [(Change, &[&str]); 4] = [
            (Resources, &["cpus", "memoryMiB"]),
            (RecordOnly, &[
                "idleSeconds", "listen", "port", "protocol", "atLogin", "image.profile", "image.reference",
                "image.build.context", "image.build.dockerfile", "image.build.args", "image.build.secrets",
            ]),
            (NewContainer, &[
                "stored.imageId", "rootGiB", "env", "secretEnv", "stored.secrets", "command", "args", "connects",
                "data.mountPoint",
            ]),
            (Same, &["stored.rootDisk"]),
        ];
        for (expected, keys) in table {
            for key in keys {
                assert_eq!(change(&[key], true), expected, "{key}");
            }
        }
        let tested: usize = table.iter().map(|(_, keys)| keys.len()).sum();
        // The rest: data.sizeGiB below, and four mappings without a value.
        assert_eq!(tested + 1 + 4, CLASSES.len());
    }

    #[test]
    fn a_data_disk_comes_and_goes_with_a_new_container_and_never_changes_its_size() {
        let both = ["data.mountPoint", "data.sizeGiB"];
        assert_eq!(change(&both, false), NewContainer);
        assert_eq!(change(&["data.sizeGiB"], true), Refused);
        assert_eq!(change(&both, true), Refused);
        assert_eq!(change(&["data.sizeGiB", "env", "cpus", "port"], true), Refused);
    }

    #[test]
    fn the_largest_change_decides() {
        assert_eq!(change(&[], true), Same);
        assert_eq!(change(&["port", "cpus"], true), Resources);
        assert_eq!(change(&["cpus", "env"], true), NewContainer);
        assert_eq!(change(&["port", "stored.imageId", "stored.rootDisk"], true), NewContainer);
        assert_eq!(change(&["stored.rootDisk", "listen"], true), RecordOnly);
    }

    #[test]
    fn a_bit_without_a_class_is_an_error_and_never_no_change() {
        assert_eq!(classify(1 << 30, index, true), Err(Unclassified(1 << 30)));
        // A key that C no longer has under this name.
        let renamed = |key: &str| if key == "env" { None } else { index(key) };
        let env = 1 << index("env").unwrap();
        assert_eq!(classify(env | 1 << index("port").unwrap(), renamed, true), Err(Unclassified(env)));
        // An index that is no bit is no key either.
        assert_eq!(classify(1, |_| Some(32), true), Err(Unclassified(1)));
    }

    /// Every key of C by its name, and no key beside them: `FIELDS` is the length
    /// of the table in C (`tests.rs`).
    #[test]
    fn every_setting_of_the_c_core_has_a_class_and_no_other() {
        assert_eq!(CLASSES.len(), FIELDS as usize);
        for (index, (key, _)) in CLASSES.iter().enumerate() {
            assert_eq!(Field::named(key).map(Field::bit), Some(1 << index), "{key}");
        }
    }
}
