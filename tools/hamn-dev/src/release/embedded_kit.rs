//! Reads the boot kit back out of a built executable.
//!
//! A host build without `HAMN_BOOT_KIT_DIR` succeeds and gives an executable
//! that cannot start service VMs, so a lost variable would otherwise release
//! one. The candidate builder therefore checks the bytes it is about to
//! ship: the three sections of `boot_kit::SEGMENT`, unpacked as
//! host/service/bootkit.c unpacks them, must be the given kit exactly.
use super::boot_kit::{INITRD_SECTION, KERNEL_SECTION, MANIFEST_SECTION, Manifest, SEGMENT};
use flate2::bufread::GzDecoder;
use sha2::{Digest, Sha256};
use std::io::{self, Read, Write};
use std::path::Path;

const MH_MAGIC_64: u32 = 0xfeed_facf;
const LC_SEGMENT_64: u32 = 0x19;

/// Accepts only a thin 64-bit Mach-O executable at `binary` that embeds the
/// kit whose manifest is `bytes`, parsed as `manifest`.
pub fn verify(binary: &Path, manifest: &Manifest, bytes: &[u8]) -> Result<(), String> {
    let data = std::fs::read(binary).map_err(|error| format!("{}: {error}", binary.display()))?;
    verify_bytes(&data, manifest, bytes).map_err(|error| format!("{}: {error}", binary.display()))
}

fn verify_bytes(data: &[u8], manifest: &Manifest, bytes: &[u8]) -> Result<(), String> {
    let member = |name: &str| section(data, name)?.ok_or_else(|| format!("the executable has no boot kit ({name})"));
    if member(MANIFEST_SECTION)? != bytes {
        return Err("the executable embeds another boot kit".into());
    }
    let packed = member(KERNEL_SECTION)?;
    // One byte more than the manifest allows tells a longer kernel apart.
    let mut unpacked = GzDecoder::new(packed).take(manifest.kernel.size + 1);
    let mut kernel = Hashing { hasher: Sha256::new(), size: 0 };
    io::copy(&mut unpacked, &mut kernel).map_err(|error| format!("the embedded kernel is damaged: {error}"))?;
    if !kernel.is(manifest.kernel.size, &manifest.kernel.sha256) || !unpacked.into_inner().into_inner().is_empty() {
        return Err("the embedded kernel does not match the boot kit".into());
    }
    let mut initrd = Hashing { hasher: Sha256::new(), size: 0 };
    initrd.write_all(member(INITRD_SECTION)?).map_err(|error| error.to_string())?;
    if !initrd.is(manifest.initrd.size, &manifest.initrd.sha256) {
        return Err("the embedded initrd does not match the boot kit".into());
    }
    Ok(())
}

struct Hashing {
    hasher: Sha256,
    size: u64,
}

impl Hashing {
    fn is(self, size: u64, sha256: &str) -> bool {
        let digest: String = self.hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
        self.size == size && digest == sha256
    }
}

impl Write for Hashing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.hasher.update(bytes);
        self.size += bytes.len() as u64;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(data.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(data.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

/// Whether the 16-byte, NUL-padded name field at `at` holds `name`.
fn named(data: &[u8], at: usize, name: &str) -> Option<bool> {
    let field = data.get(at..at.checked_add(16)?)?;
    Some(field.iter().copied().eq(name.bytes().chain(std::iter::repeat(0)).take(16)))
}

/// The contents of the section `name` of [`SEGMENT`]; `None` when the
/// executable has no such section.
fn section<'a>(data: &'a [u8], name: &str) -> Result<Option<&'a [u8]>, String> {
    find_section(data, name).ok_or_else(|| "not a well-formed 64-bit Mach-O executable".to_owned())
}

/// `None` for a malformed file.
fn find_section<'a>(data: &'a [u8], name: &str) -> Option<Option<&'a [u8]>> {
    if u32_at(data, 0)? != MH_MAGIC_64 {
        return None;
    }
    let mut at = 32usize;
    for _ in 0..u32_at(data, 16)? {
        let (command, size) = (u32_at(data, at)?, u32_at(data, at + 4)? as usize);
        if size < 8 {
            return None;
        }
        if command == LC_SEGMENT_64 && named(data, at + 8, SEGMENT)? {
            for index in 0..u32_at(data, at + 64)? as usize {
                let header = at + 72 + index.checked_mul(80)?;
                if header + 80 > at + size {
                    return None;
                }
                if named(data, header, name)? {
                    let length = usize::try_from(u64_at(data, header + 40)?).ok()?;
                    let offset = u32_at(data, header + 48)? as usize;
                    return Some(Some(data.get(offset..offset.checked_add(length)?)?));
                }
            }
        }
        at = at.checked_add(size)?;
    }
    Some(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::release::boot_kit::validate;
    use crate::release::files::sha256_file;
    use crate::support::boot_kit::fixture;
    use crate::support::tmp::TempDir;
    use flate2::{Compression, write::GzEncoder};
    use std::fs;

    fn padded(name: &str) -> [u8; 16] {
        let mut field = [0u8; 16];
        field[..name.len()].copy_from_slice(name.as_bytes());
        field
    }

    /// A Mach-O file of an unrelated command and one segment `segment` with
    /// `sections`.
    fn mach_o(segment: &str, sections: &[(&str, &[u8])]) -> Vec<u8> {
        let command_size = 72 + 80 * sections.len();
        let mut data = Vec::new();
        for value in [MH_MAGIC_64, 0x0100_000c, 0, 2, 2, (16 + command_size) as u32, 0, 0] {
            data.extend_from_slice(&value.to_le_bytes());
        }
        // LC_UUID stands for the commands that a reader has to skip.
        data.extend_from_slice(&0x1bu32.to_le_bytes());
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&[7u8; 8]);
        data.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        data.extend_from_slice(&(command_size as u32).to_le_bytes());
        data.extend_from_slice(&padded(segment));
        data.extend_from_slice(&[0u8; 32 + 8]);
        data.extend_from_slice(&(sections.len() as u32).to_le_bytes());
        data.extend_from_slice(&[0u8; 4]);
        let mut offset = data.len() + 80 * sections.len();
        for (name, contents) in sections {
            data.extend_from_slice(&padded(name));
            data.extend_from_slice(&padded(segment));
            data.extend_from_slice(&0u64.to_le_bytes());
            data.extend_from_slice(&(contents.len() as u64).to_le_bytes());
            data.extend_from_slice(&(offset as u32).to_le_bytes());
            data.extend_from_slice(&[0u8; 28]);
            offset += contents.len();
        }
        for (_, contents) in sections {
            data.extend_from_slice(contents);
        }
        data
    }

    fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn only_an_executable_with_exactly_the_kit_is_accepted() {
        let directory = TempDir::new("hamn-embedded-kit-");
        fixture(directory.path());
        let (manifest, bytes) = validate(directory.path(), &sha256_file).unwrap();
        let kernel = fs::read(directory.path().join("kernel")).unwrap();
        let initrd = fs::read(directory.path().join("initrd")).unwrap();
        let packed = gzip(&kernel);
        let built = |manifest_bytes: &[u8], kernel: &[u8], initrd: &[u8]| {
            mach_o(
                SEGMENT,
                &[(MANIFEST_SECTION, manifest_bytes), (KERNEL_SECTION, kernel), (INITRD_SECTION, initrd)],
            )
        };
        let good = built(&bytes, &packed, &initrd);
        verify_bytes(&good, &manifest, &bytes).unwrap();
        let path = directory.path().join("hamn");
        fs::write(&path, &good).unwrap();
        verify(&path, &manifest, &bytes).unwrap();

        let refused = |data: &[u8], message: &str| {
            let error = verify_bytes(data, &manifest, &bytes).unwrap_err();
            assert!(error.contains(message), "{message:?}: {error}");
        };
        // What a build without HAMN_BOOT_KIT_DIR gives.
        refused(&mach_o("__TEXT", &[("__text", b"code")]), "no boot kit");
        refused(&mach_o("__TEXT", &[(MANIFEST_SECTION, &bytes)]), "no boot kit");
        refused(&mach_o(SEGMENT, &[(MANIFEST_SECTION, &bytes)]), "no boot kit (__kernel)");
        refused(&mach_o(SEGMENT, &[(MANIFEST_SECTION, &bytes), (KERNEL_SECTION, &packed)]), "no boot kit (__initrd)");
        let mut other = bytes.clone();
        *other.iter_mut().find(|byte| **byte == b'f').unwrap() = b'e';
        refused(&built(&other, &packed, &initrd), "another boot kit");
        let mut longer = kernel.clone();
        longer.push(0);
        let mut changed = kernel.clone();
        changed[100] ^= 1;
        for wrong in [&longer[..], &changed[..], &kernel[..kernel.len() - 1], b""] {
            refused(&built(&bytes, &gzip(wrong), &initrd), "embedded kernel");
        }
        refused(&built(&bytes, &packed[..packed.len() - 1], &initrd), "embedded kernel");
        refused(&built(&bytes, &[&packed[..], b"\0"].concat(), &initrd), "embedded kernel");
        refused(&built(&bytes, &kernel, &initrd), "embedded kernel");
        refused(&built(&bytes, &packed, &initrd[1..]), "embedded initrd");
        refused(&built(&bytes, &packed, &[&initrd[..], b"\0"].concat()), "embedded initrd");
    }

    #[test]
    fn malformed_executables_are_errors() {
        let good = mach_o(SEGMENT, &[(MANIFEST_SECTION, b"contents")]);
        assert_eq!(section(&good, MANIFEST_SECTION), Ok(Some(&b"contents"[..])));
        for length in 0..good.len() {
            assert!(section(&good[..length], MANIFEST_SECTION).is_err(), "cut at {length}");
        }
        // Section size, section offset, command size and command count.
        for (at, value) in [(120 + 40, u32::MAX), (120 + 48, u32::MAX), (52, 0), (52, 72), (16, u32::MAX)] {
            let mut data = good.clone();
            data[at..at + 4].copy_from_slice(&value.to_le_bytes());
            let missing = if at == 16 { "__other" } else { MANIFEST_SECTION };
            assert!(section(&data, missing).is_err(), "{value} at {at}");
        }
        assert!(section(b"#!/bin/sh\n", MANIFEST_SECTION).is_err());
        assert_eq!(section(&good, "__manifes"), Ok(None));
    }
}
