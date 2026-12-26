//! The boot kit directory (`HAMN_BOOT_KIT_DIR`) that a host build embeds:
//! `make -C guest boot-kit` writes it, build.rs links it into the executable
//! and host/service/bootkit.c unpacks it.
//!
//! build.rs includes this file, so it uses the standard library only and
//! takes the digest function from its caller.
//!
//! The directory holds three regular files: `kernel` (an uncompressed arm64
//! Linux `Image`), `initrd` (one gzip stream) and `manifest`, ASCII text of
//! exactly four newline-ended lines:
//!
//! ```text
//! hamn-boot-kit 1
//! release <kernel release: 1 to 64 of A-Z a-z 0-9 . _ + ~ ->
//! kernel <size in bytes> <SHA-256, 64 lowercase hex digits>
//! initrd <size in bytes> <SHA-256, 64 lowercase hex digits>
//! ```
//!
//! Other files are ignored; the producer may leave its evidence beside them.
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

/// The segment of the executable that holds the kit. host/service/bootkit.c
/// names it and its sections too.
pub const SEGMENT: &str = "__HAMN_KIT";
pub const MANIFEST_SECTION: &str = "__manifest";
/// The kernel, compressed as one gzip stream.
pub const KERNEL_SECTION: &str = "__kernel";
/// The initial RAM disk as it is.
pub const INITRD_SECTION: &str = "__initrd";

/// Size limits in bytes, which the executable's own reader shares.
pub const MANIFEST_LIMIT: u64 = 512;
pub const KERNEL_LIMIT: u64 = 128 << 20;
pub const INITRD_LIMIT: u64 = 32 << 20;
/// What the kit may add to the executable, compressed. The archive that
/// carries the executable must stay below the 128 MiB that installed clients
/// accept.
#[allow(dead_code)] // Only build.rs compresses a kit.
pub const EMBEDDED_LIMIT: u64 = 64 << 20;

#[derive(Debug, PartialEq)]
pub struct Member {
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, PartialEq)]
pub struct Manifest {
    pub release: String,
    pub kernel: Member,
    pub initrd: Member,
}

/// Parses the exact form above; any other byte sequence is refused.
pub fn parse_manifest(bytes: &[u8]) -> Result<Manifest, String> {
    let malformed = || "boot kit manifest is malformed".to_owned();
    if bytes.len() as u64 > MANIFEST_LIMIT || !bytes.is_ascii() {
        return Err(malformed());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| malformed())?;
    let body = text.strip_prefix("hamn-boot-kit 1\n").and_then(|text| text.strip_suffix('\n')).ok_or_else(malformed)?;
    let lines: Vec<&str> = body.split('\n').collect();
    let [release, kernel, initrd] = lines.as_slice() else {
        return Err(malformed());
    };
    let release = release.strip_prefix("release ").ok_or_else(malformed)?;
    let release_byte = |byte: u8| byte.is_ascii_alphanumeric() || b"._+~-".contains(&byte);
    if !(1..=64).contains(&release.len()) || !release.bytes().all(release_byte) {
        return Err(malformed());
    }
    let member = |line: &str, name: &str, limit: u64| {
        let (size, sha256) = line.strip_prefix(name)?.strip_prefix(' ')?.split_once(' ')?;
        let decimal = !size.starts_with('0') && !size.is_empty() && size.bytes().all(|byte| byte.is_ascii_digit());
        let digest = sha256.len() == 64 && sha256.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
        let size = size.parse().ok().filter(|size| decimal && digest && *size <= limit)?;
        Some(Member { size, sha256: sha256.to_owned() })
    };
    Ok(Manifest {
        release: release.to_owned(),
        kernel: member(kernel, "kernel", KERNEL_LIMIT).ok_or_else(malformed)?,
        initrd: member(initrd, "initrd", INITRD_LIMIT).ok_or_else(malformed)?,
    })
}

/// Checks a kit directory in full and returns its manifest, parsed and as
/// bytes. `sha256` gives the lowercase hex digest of a file. Reads only.
pub fn validate(
    directory: &Path,
    sha256: &dyn Fn(&Path) -> Result<String, String>,
) -> Result<(Manifest, Vec<u8>), String> {
    for name in ["manifest", "kernel", "initrd"] {
        let path = directory.join(name);
        // Not a link: the bytes checked here are the ones embedded.
        if !fs::symlink_metadata(&path).is_ok_and(|info| info.file_type().is_file()) {
            return Err(format!("boot kit has no regular file {}", path.display()));
        }
    }
    let read = |name: &str, limit: u64| {
        let path = directory.join(name);
        let mut bytes = Vec::new();
        File::open(&path)
            .and_then(|file| file.take(limit).read_to_end(&mut bytes))
            .map_err(|error| format!("{}: {error}", path.display()))?;
        Ok::<_, String>(bytes)
    };
    let bytes = read("manifest", MANIFEST_LIMIT + 1)?;
    let manifest = parse_manifest(&bytes)?;
    for (name, member) in [("kernel", &manifest.kernel), ("initrd", &manifest.initrd)] {
        let path = directory.join(name);
        let size = fs::metadata(&path).map_err(|error| format!("{}: {error}", path.display()))?.len();
        if size != member.size || sha256(&path)? != member.sha256 {
            return Err(format!("boot kit {name} does not match its manifest"));
        }
    }
    // The arm64 boot protocol puts this magic at offset 56 of an Image. The
    // compressed vmlinuz that distributions ship has none, and
    // VZLinuxBootLoader cannot start it.
    if read("kernel", 64)?.get(56..60) != Some(b"ARM\x64".as_slice()) {
        return Err("boot kit kernel is not an uncompressed arm64 Image".into());
    }
    if !read("initrd", 3)?.starts_with(&[0x1f, 0x8b, 8]) {
        return Err("boot kit initrd is not gzip-compressed".into());
    }
    Ok((manifest, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::files::sha256_file;
    use crate::support::boot_kit::{fixture, manifest_of};
    use crate::support::tmp::TempDir;

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn only_the_exact_manifest_form_is_parsed() {
        let text =
            format!("hamn-boot-kit 1\nrelease 6.8.0-139-generic\nkernel 134217728 {DIGEST}\ninitrd 1 {DIGEST}\n");
        let manifest = parse_manifest(text.as_bytes()).unwrap();
        assert_eq!(manifest.release, "6.8.0-139-generic");
        assert_eq!(manifest.kernel, Member { size: 134_217_728, sha256: DIGEST.into() });
        assert_eq!(manifest.initrd, Member { size: 1, sha256: DIGEST.into() });
        for length in 0..text.len() {
            assert!(parse_manifest(&text.as_bytes()[..length]).is_err(), "cut at {length}");
        }
        for (from, to) in [
            ("kit 1", "kit 2"),
            ("kit 1\n", "kit 1\r\n"),
            ("release 6.8.0-139-generic\n", ""),
            ("6.8.0-139-generic", ""),
            ("6.8.0-139-generic", "a b"),
            ("6.8.0-139-generic", "../r"),
            ("6.8.0-139-generic", "é"),
            ("6.8.0-139-generic", &"r".repeat(65)),
            ("kernel 134217728", "kernel 134217729"),
            ("kernel 134217728", "kernel 0"),
            ("kernel 134217728", "kernel 01"),
            ("kernel 134217728", "kernel +1"),
            ("kernel 134217728", "kernel  1"),
            ("kernel 134217728", "kernel "),
            ("kernel 134217728", "kernel 99999999999999999999999"),
            ("kernel 1", "vmlinuz 1"),
            ("initrd 1 ", "initrd 33554433 "),
            ("initrd 1 0123", "initrd 1 012"),
            ("initrd 1 0123", "initrd 1 01230"),
            ("initrd 1 0123456789abcdef", "initrd 1 0123456789ABCDEF"),
        ] {
            let changed = text.replacen(from, to, 1);
            assert_ne!(changed, text, "{from:?}");
            assert!(parse_manifest(changed.as_bytes()).is_err(), "{from:?} -> {to:?}");
        }
        assert!(parse_manifest(format!("{text}\n").as_bytes()).is_err());
        assert!(parse_manifest(format!("{text}\0").as_bytes()).is_err());
        assert!(parse_manifest(format!("{text}modules 1 {DIGEST}\n").as_bytes()).is_err());
    }

    /// A fixture kit after `change`, with its manifest made again when
    /// `reseal`, is refused with `message`.
    fn refused(change: &dyn Fn(&Path), reseal: bool, message: &str) {
        let directory = TempDir::new("hamn-boot-kit-");
        fixture(directory.path());
        change(directory.path());
        if reseal {
            fs::write(directory.path().join("manifest"), manifest_of(directory.path())).unwrap();
        }
        let error = validate(directory.path(), &sha256_file).unwrap_err();
        assert!(error.contains(message), "{message:?}: {error}");
    }

    /// `make -C guest boot-kit` with a program in the place of its tool, which
    /// prints the kernel that it was given.
    #[test]
    fn a_kernel_is_unpacked_to_a_file_that_nobody_else_has() {
        let directory = TempDir::new("hamn-boot-kit-");
        let path = |name: &str| directory.path().join(name);
        for name in ["out", "modules"] {
            fs::create_dir(path(name)).unwrap();
        }
        for (name, text) in [("kernel", "a kernel"), ("init", ""), ("other", "of the user"), ("tool", "#!/bin/sh\ncat \"$2\"\n")] {
            fs::write(path(name), text).unwrap();
        }
        fs::set_permissions(path("tool"), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(path("other"), path("out/.unpacked")).unwrap();
        let mut command = std::process::Command::new("make");
        command.args(["-C", concat!(env!("CARGO_MANIFEST_DIR"), "/../../guest"), "boot-kit"]);
        for (variable, name) in
            [("KIT_TOOL", "tool"), ("INIT", "init"), ("KERNEL", "kernel"), ("MODULES", "modules"), ("OUT", "out")]
        {
            command.arg(format!("{variable}={}", path(name).display()));
        }
        let output = command.output().unwrap();
        assert!(output.status.success() && String::from_utf8_lossy(&output.stdout).contains("a kernel"), "{output:?}");
        assert_eq!(fs::read_to_string(path("other")).unwrap(), "of the user");
        let left: Vec<_> = fs::read_dir(path("out")).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(left, [".unpacked"]);
    }

    #[test]
    fn a_kit_must_match_its_manifest_and_hold_bootable_formats() {
        let directory = TempDir::new("hamn-boot-kit-");
        fixture(directory.path());
        let (manifest, bytes) = validate(directory.path(), &sha256_file).unwrap();
        assert_eq!(parse_manifest(&bytes).unwrap(), manifest);
        assert_eq!(manifest.kernel.sha256, sha256_file(&directory.path().join("kernel")).unwrap());

        for name in ["kernel", "initrd", "manifest"] {
            refused(&|kit| fs::remove_file(kit.join(name)).unwrap(), false, "no regular file");
            let link = |kit: &Path| {
                fs::rename(kit.join(name), kit.join("target")).unwrap();
                std::os::unix::fs::symlink(kit.join("target"), kit.join(name)).unwrap();
            };
            refused(&link, false, "no regular file");
        }
        for name in ["kernel", "initrd"] {
            let edit = |change: fn(&mut Vec<u8>)| {
                move |kit: &Path| {
                    let mut bytes = fs::read(kit.join(name)).unwrap();
                    change(&mut bytes);
                    fs::write(kit.join(name), bytes).unwrap();
                }
            };
            let message = format!("boot kit {name} does not match its manifest");
            refused(&edit(|bytes| *bytes.last_mut().unwrap() ^= 1), false, &message);
            refused(&edit(|bytes| bytes.truncate(bytes.len() - 1)), false, &message);
            refused(&edit(|bytes| bytes.push(0)), false, &message);
        }
        // A manifest that is right about the wrong kind of file.
        let kernel = |bytes: Vec<u8>| move |kit: &Path| fs::write(kit.join("kernel"), &bytes).unwrap();
        let vmlinuz = b"\x1f\x8b\x08 a compressed vmlinuz, longer than sixty-four bytes of header....";
        refused(&kernel(vmlinuz.into()), true, "arm64 Image");
        refused(&kernel(b"short".into()), true, "arm64 Image");
        refused(&|kit| fs::write(kit.join("initrd"), b"070701 plain cpio").unwrap(), true, "not gzip");
        refused(&|kit| fs::write(kit.join("initrd"), b"").unwrap(), true, "malformed");
    }
}
