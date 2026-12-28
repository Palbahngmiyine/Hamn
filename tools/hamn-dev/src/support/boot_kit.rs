//! Boot kits for tests: the exact directory form of `release::boot_kit`, with
//! a kernel and an initial RAM disk that no VM could run.
use crate::release::files::sha256_file;
use flate2::{Compression, write::GzEncoder};
use std::fs;
use std::io::Write;
use std::path::Path;

/// The manifest that describes the `kernel` and `initrd` in `directory`.
pub fn manifest_of(directory: &Path) -> String {
    let member = |name: &str| {
        let path = directory.join(name);
        format!("{name} {} {}\n", fs::metadata(&path).unwrap().len(), sha256_file(&path).unwrap())
    };
    format!("hamn-boot-kit 1\nrelease 0.0.0-fixture\n{}{}", member("kernel"), member("initrd"))
}

/// Creates `directory` if needed and writes the kit into it, always with the
/// same bytes.
pub fn fixture(directory: &Path) {
    write(directory, (0..200_000u32).map(|index| (index % 251) as u8));
}

/// `fixture` with a kernel of 20 MiB that does not compress, about what a
/// real kernel adds to the executable and to the host archive.
pub fn release_sized_fixture(directory: &Path) {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    write(
        directory,
        (0..20 << 20).map(move |_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 32) as u8
        }),
    );
}

fn write(directory: &Path, code: impl Iterator<Item = u8>) {
    fs::create_dir_all(directory).unwrap();
    let mut kernel = vec![0u8; 56];
    kernel.extend_from_slice(b"ARM\x64");
    kernel.extend(code);
    fs::write(directory.join("kernel"), kernel).unwrap();
    let mut initrd = GzEncoder::new(Vec::new(), Compression::default());
    initrd.write_all(b"initial RAM disk fixture\n").unwrap();
    fs::write(directory.join("initrd"), initrd.finish().unwrap()).unwrap();
    fs::write(directory.join("manifest"), manifest_of(directory)).unwrap();
}
