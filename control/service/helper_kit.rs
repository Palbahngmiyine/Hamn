//! The helper kit: the connection helper (guest/helper) for each architecture
//! that a Docker Engine of Linux and Windows may run on, and the list of
//! their digests. `make helper-kit` writes it, build.rs puts the directory
//! `HAMN_HELPER_KIT_DIR` into the executable of Linux and Windows, and
//! `helper_image` makes the image of a helper from it.
//!
//! build.rs and tools/hamn-dev include this file too, so that its form is
//! written once. It uses the standard library only, in the oldest edition,
//! and takes the digest function from its caller.
//!
//! The directory holds three regular files: `amd64` and `arm64`, each a Linux
//! program that needs nothing beside it, and `manifest`, ASCII text of exactly
//! three newline-ended lines:
//!
//! ```text
//! hamn-helper-kit 1
//! amd64 <size in bytes> <SHA-256, 64 lowercase hex digits>
//! arm64 <size in bytes> <SHA-256, 64 lowercase hex digits>
//! ```
//!
//! Other files are ignored.
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

pub const MANIFEST: &str = "manifest";
/// Size limits in bytes.
pub const MANIFEST_LIMIT: u64 = 512;
pub const PROGRAM_LIMIT: u64 = 4 << 20;

/// An architecture of the kit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Architecture {
    Amd64,
    Arm64,
}

impl Architecture {
    pub const ALL: [Architecture; 2] = [Architecture::Amd64, Architecture::Arm64];

    /// What an image calls it, and the name of its file in the kit.
    pub fn name(self) -> &'static str {
        match self {
            Architecture::Amd64 => "amd64",
            Architecture::Arm64 => "arm64",
        }
    }

    /// `e_machine` of its programs.
    fn elf_machine(self) -> u16 {
        match self {
            Architecture::Amd64 => 62,
            Architecture::Arm64 => 183,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub size: u64,
    pub sha256: String,
}

/// The digest list, in the order of [`Architecture::ALL`].
#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    members: [Member; 2],
}

impl Manifest {
    pub fn member(&self, architecture: Architecture) -> &Member {
        &self.members[architecture as usize]
    }

    /// Parses the exact form above; any other byte sequence is refused.
    pub fn parse(bytes: &[u8]) -> Result<Manifest, String> {
        let malformed = || "helper kit manifest is malformed".to_owned();
        if bytes.len() as u64 > MANIFEST_LIMIT {
            return Err(malformed());
        }
        let text = std::str::from_utf8(bytes).map_err(|_| malformed())?;
        let body = text.strip_prefix("hamn-helper-kit 1\n").and_then(|text| text.strip_suffix('\n'));
        let lines: Vec<&str> = body.ok_or_else(malformed)?.split('\n').collect();
        if lines.len() != 2 {
            return Err(malformed());
        }
        let member = |architecture: Architecture| {
            let line = lines[architecture as usize].strip_prefix(architecture.name())?.strip_prefix(' ')?;
            let (size, sha256) = line.split_once(' ')?;
            let decimal = !size.starts_with('0') && !size.is_empty() && size.bytes().all(|byte| byte.is_ascii_digit());
            let digest = sha256.len() == 64 && sha256.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
            let size = size.parse().ok().filter(|size| decimal && digest && *size <= PROGRAM_LIMIT)?;
            Some(Member { size, sha256: sha256.to_owned() })
        };
        Ok(Manifest {
            members: [
                member(Architecture::Amd64).ok_or_else(malformed)?,
                member(Architecture::Arm64).ok_or_else(malformed)?,
            ],
        })
    }
}

/// The manifest of programs with these sizes and digests.
#[allow(dead_code)] // Only tools/hamn-dev writes a kit.
pub fn manifest_text(amd64: &Member, arm64: &Member) -> String {
    let line = |name: &str, member: &Member| format!("{name} {} {}\n", member.size, member.sha256);
    format!("hamn-helper-kit 1\n{}{}", line("amd64", amd64), line("arm64", arm64))
}

/// Refuses what cannot be the only file of an image for `architecture`:
/// anything but a 64-bit Linux program for it that asks for no dynamic loader.
pub fn check_program(architecture: Architecture, bytes: &[u8]) -> Result<(), String> {
    let name = architecture.name();
    let number = |at: usize, length: usize| {
        let field = bytes.get(at..at.checked_add(length)?)?;
        Some(field.iter().rev().fold(0u64, |number, byte| number << 8 | u64::from(*byte)))
    };
    // Magic, 64 bits, little endian; then executable or position-independent.
    if !bytes.starts_with(b"\x7fELF\x02\x01") || !matches!(number(16, 2), Some(2) | Some(3)) {
        return Err(format!("helper kit {name} is not a Linux program"));
    }
    if number(18, 2) != Some(u64::from(architecture.elf_machine())) {
        return Err(format!("helper kit {name} is a program for another architecture"));
    }
    let loader = || {
        let (table, size, count) = (number(32, 8)? as usize, number(54, 2)? as usize, number(56, 2)? as usize);
        let mut found = count == 0 || size < 56;
        for index in 0..count {
            // Type 3 is PT_INTERP.
            found |= number(table.checked_add(index * size)?, 4)? == 3;
        }
        Some(found)
    };
    match loader() {
        Some(false) => Ok(()),
        _ => Err(format!("helper kit {name} is not a static program")),
    }
}

/// Checks a kit directory in full. `sha256` gives the lowercase hex digest of
/// a file. Reads only.
pub fn validate(directory: &Path, sha256: &dyn Fn(&Path) -> Result<String, String>) -> Result<(), String> {
    let read = |name: &str, limit: u64| {
        let path = directory.join(name);
        // Not a link: the bytes checked here are the ones embedded.
        if !fs::symlink_metadata(&path).is_ok_and(|info| info.file_type().is_file()) {
            return Err(format!("helper kit has no regular file {}", path.display()));
        }
        let mut bytes = Vec::new();
        File::open(&path)
            .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok(bytes)
    };
    let manifest = Manifest::parse(&read(MANIFEST, MANIFEST_LIMIT)?)?;
    for &architecture in &Architecture::ALL {
        let name = architecture.name();
        let (member, bytes) = (manifest.member(architecture), read(name, PROGRAM_LIMIT)?);
        if bytes.len() as u64 != member.size || sha256(&directory.join(name))? != member.sha256 {
            return Err(format!("helper kit {name} does not match its manifest"));
        }
        check_program(architecture, &bytes)?;
    }
    Ok(())
}

/// Programs for tests, which no kernel could run.
#[cfg(test)]
pub mod fixture {
    use super::*;
    use sha2::{Digest, Sha256};

    pub fn sha256(bytes: &[u8]) -> String {
        Sha256::digest(bytes).iter().map(|byte| format!("{byte:02x}")).collect()
    }

    pub fn sha256_file(path: &Path) -> Result<String, String> {
        fs::read(path).map(|bytes| sha256(&bytes)).map_err(|error| error.to_string())
    }

    /// The headers of a static program, one loadable segment, and some code.
    pub fn program(architecture: Architecture) -> Vec<u8> {
        let mut bytes = b"\x7fELF\x02\x01\x01".to_vec();
        bytes.resize(16, 0);
        bytes.extend_from_slice(&[2, 0, if architecture == Architecture::Amd64 { 62 } else { 183 }, 0, 1, 0, 0, 0]);
        bytes.resize(32, 0);
        bytes.push(64); // the program headers follow this one
        bytes.resize(54, 0);
        bytes.extend_from_slice(&[56, 0, 1, 0]);
        bytes.resize(64, 0);
        bytes.push(1); // PT_LOAD
        bytes.resize(64 + 56, 0);
        bytes.extend(architecture.name().bytes().cycle().take(3000));
        bytes
    }

    pub fn member(bytes: &[u8]) -> Member {
        Member { size: bytes.len() as u64, sha256: sha256(bytes) }
    }

    /// The manifest of the two programs of [`program`].
    pub fn manifest() -> String {
        manifest_text(&member(&program(Architecture::Amd64)), &member(&program(Architecture::Arm64)))
    }
}

#[cfg(test)]
mod tests {
    use super::fixture::{manifest, member, program, sha256, sha256_file};
    use super::*;
    use std::path::PathBuf;

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn only_the_exact_manifest_form_is_parsed() {
        let text = format!("hamn-helper-kit 1\namd64 4194304 {DIGEST}\narm64 1 {DIGEST}\n");
        let manifest = Manifest::parse(text.as_bytes()).unwrap();
        assert_eq!(manifest.member(Architecture::Amd64), &Member { size: 4_194_304, sha256: DIGEST.into() });
        assert_eq!(manifest.member(Architecture::Arm64), &Member { size: 1, sha256: DIGEST.into() });
        let [amd64, arm64] = [Architecture::Amd64, Architecture::Arm64].map(|each| manifest.member(each));
        assert_eq!(manifest_text(amd64, arm64), text);
        for length in 0..text.len() {
            assert!(Manifest::parse(&text.as_bytes()[..length]).is_err(), "cut at {length}");
        }
        for (from, to) in [
            ("kit 1", "kit 2"),
            ("kit 1\n", "kit 1\r\n"),
            ("hamn-helper-kit", "hamn-boot-kit"),
            ("amd64", "arm64"),
            ("arm64", "amd64"),
            ("amd64 4194304", "amd64 4194305"),
            ("amd64 4194304", "amd64 0"),
            ("amd64 4194304", "amd64 04"),
            ("amd64 4194304", "amd64 +4"),
            ("amd64 4194304", "amd64  4"),
            ("amd64 4194304", "amd64 "),
            ("amd64 4194304", "amd64 99999999999999999999999"),
            ("arm64 1 0123", "arm64 1 012"),
            ("arm64 1 0123", "arm64 1 01230"),
            ("arm64 1 0123456789abcdef", "arm64 1 0123456789ABCDEF"),
            ("arm64 1 0123", "arm64 1 é12"),
        ] {
            let changed = text.replacen(from, to, 1);
            assert_ne!(changed, text, "{from:?}");
            assert!(Manifest::parse(changed.as_bytes()).is_err(), "{from:?} -> {to:?}");
        }
        for more in ["\n", "\0", "riscv64 1 0123\n"] {
            assert!(Manifest::parse(format!("{text}{more}").as_bytes()).is_err(), "{more:?}");
        }
        assert!(Manifest::parse(&[&b"hamn-helper-kit 1\n"[..], &[0xff; 40]].concat()).is_err());
    }

    #[test]
    fn only_static_programs_of_the_right_architecture_are_accepted() {
        let changed = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut bytes = program(Architecture::Arm64);
            change(&mut bytes);
            check_program(Architecture::Arm64, &bytes)
        };
        for architecture in Architecture::ALL {
            check_program(architecture, &program(architecture)).unwrap();
        }
        changed(&|bytes| bytes[16] = 3).unwrap(); // position-independent
        for (message, change) in [
            ("not a Linux program", &(|bytes: &mut Vec<u8>| bytes.clear()) as &dyn Fn(&mut Vec<u8>)),
            ("not a Linux program", &|bytes| bytes.truncate(17)),
            ("not a Linux program", &|bytes| *bytes = b"#!/bin/sh\necho a script that is long enough\n".to_vec()),
            ("not a Linux program", &|bytes| bytes[4] = 1),
            ("not a Linux program", &|bytes| bytes[5] = 2),
            ("not a Linux program", &|bytes| bytes[16] = 1),
            ("another architecture", &|bytes| *bytes = program(Architecture::Amd64)),
            ("another architecture", &|bytes| bytes[19] = 1),
            ("not a static program", &|bytes| bytes[64] = 3),
            ("not a static program", &|bytes| bytes[56] = 0),
            ("not a static program", &|bytes| bytes[56] = 200),
            ("not a static program", &|bytes| bytes[54] = 0),
            ("not a static program", &|bytes| bytes[32..40].copy_from_slice(&[0xff; 8])),
            ("not a static program", &|bytes| bytes.truncate(64)),
        ] {
            let error = changed(change).unwrap_err();
            assert!(error.contains(message), "{message:?}: {error}");
        }
        // A loader is found behind other segments as well.
        let mut two = program(Architecture::Arm64);
        two[56] = 2;
        two[64 + 56..][..4].copy_from_slice(&[3, 0, 0, 0]);
        assert!(check_program(Architecture::Arm64, &two).unwrap_err().contains("not a static program"));
    }

    struct Kit(PathBuf);

    impl Kit {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("hamn-helper-kit-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir(&path).unwrap();
            for architecture in Architecture::ALL {
                fs::write(path.join(architecture.name()), program(architecture)).unwrap();
            }
            fs::write(path.join(MANIFEST), manifest()).unwrap();
            Kit(path)
        }

        fn refused(&self, message: &str) {
            let error = validate(&self.0, &sha256_file).unwrap_err();
            assert!(error.contains(message), "{message:?}: {error}");
        }
    }

    impl Drop for Kit {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_kit_must_match_its_digest_list() {
        validate(&Kit::new("good").0, &sha256_file).unwrap();
        for name in ["amd64", "arm64", MANIFEST] {
            let kit = Kit::new("missing");
            fs::remove_file(kit.0.join(name)).unwrap();
            kit.refused("no regular file");
            fs::create_dir(kit.0.join(name)).unwrap();
            kit.refused("no regular file");
        }
        #[cfg(unix)]
        for name in ["amd64", "arm64", MANIFEST] {
            let kit = Kit::new("link");
            fs::rename(kit.0.join(name), kit.0.join("target")).unwrap();
            std::os::unix::fs::symlink(kit.0.join("target"), kit.0.join(name)).unwrap();
            kit.refused("no regular file");
        }
        for name in ["amd64", "arm64"] {
            for change in [
                |bytes: &mut Vec<u8>| *bytes.last_mut().unwrap() ^= 1,
                |bytes: &mut Vec<u8>| bytes.truncate(bytes.len() - 1),
                |bytes: &mut Vec<u8>| bytes.push(0),
            ] {
                let kit = Kit::new("changed");
                let mut bytes = fs::read(kit.0.join(name)).unwrap();
                change(&mut bytes);
                fs::write(kit.0.join(name), bytes).unwrap();
                kit.refused(&format!("helper kit {name} does not match its manifest"));
            }
        }
        // A list that is right about the wrong programs.
        let kit = Kit::new("swapped");
        let [amd64, arm64] = Architecture::ALL.map(program);
        fs::write(kit.0.join("amd64"), &arm64).unwrap();
        fs::write(kit.0.join("arm64"), &amd64).unwrap();
        fs::write(kit.0.join(MANIFEST), manifest_text(&member(&arm64), &member(&amd64))).unwrap();
        kit.refused("another architecture");
        assert_eq!(sha256(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }
}
