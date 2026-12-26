//! `hamn-dev release helper-kit AMD64 ARM64 OUT` (`make helper-kit`): the kit
//! directory that `HAMN_HELPER_KIT_DIR` gives to a Linux or Windows build,
//! from the two helpers that `make -C guest helper` built, each on a machine
//! or with a compiler for its architecture.
use super::files::{sha256_file, write_new};
use super::helper_kit::{self, Architecture, MANIFEST, Member};
use std::fs;
use std::path::Path;

pub fn main(args: &[String]) -> Result<(), String> {
    let [amd64, arm64, out] = args else {
        return Err("usage: hamn-dev release helper-kit AMD64 ARM64 OUT".into());
    };
    assemble([Path::new(amd64), Path::new(arm64)], Path::new(out))
}

/// Writes the kit of PROGRAMS, in the order of [`Architecture::ALL`], into the
/// directory OUT, which is created if needed. Files of an earlier kit are
/// removed and new ones made, so whatever one was a link to stays as it is.
/// After a failure OUT has no manifest, and so is no kit.
fn assemble(programs: [&Path; 2], out: &Path) -> Result<(), String> {
    let at = |path: &Path, error: std::io::Error| format!("{}: {error}", path.display());
    let make_free = |path: &Path| match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(at(path, error)),
        _ => Ok(()),
    };
    fs::create_dir_all(out).map_err(|error| at(out, error))?;
    let manifest = out.join(MANIFEST);
    make_free(&manifest)?;
    let mut members = Vec::new();
    for (program, architecture) in programs.into_iter().zip(Architecture::ALL) {
        let bytes = fs::read(program).map_err(|error| at(program, error))?;
        helper_kit::check_program(architecture, &bytes).map_err(|error| format!("{}: {error}", program.display()))?;
        let member = out.join(architecture.name());
        make_free(&member)?;
        write_new(&member, &bytes)?;
        members.push(Member { size: bytes.len() as u64, sha256: sha256_file(&member)? });
    }
    write_new(&manifest, helper_kit::manifest_text(&members[0], &members[1]).as_bytes())?;
    helper_kit::validate(out, &sha256_file).inspect_err(|_| {
        let _ = fs::remove_file(&manifest);
    })
}

#[cfg(test)]
mod tests {
    use super::super::helper_kit::{PROGRAM_LIMIT, fixture};
    use super::*;
    use crate::support::tmp::TempDir;

    #[test]
    fn a_kit_is_made_of_two_programs_and_replaces_an_older_one() {
        let directory = TempDir::new("hamn-helper-kit-");
        let (inputs, out) = (directory.path(), directory.path().join("new/kit"));
        let paths = Architecture::ALL.map(|architecture| inputs.join(architecture.name()));
        for (path, architecture) in paths.iter().zip(Architecture::ALL) {
            fs::write(path, fixture::program(architecture)).unwrap();
        }
        let [amd64, arm64] = [paths[0].as_path(), paths[1].as_path()];
        for _ in 0..2 {
            assemble([amd64, arm64], &out).unwrap();
            assert_eq!(fs::read_to_string(out.join(MANIFEST)).unwrap(), fixture::manifest());
            helper_kit::validate(&out, &sha256_file).unwrap();
        }
        let refused = |programs: [&Path; 2], message: &str| {
            assemble([amd64, arm64], &out).unwrap();
            let error = assemble(programs, &out).unwrap_err();
            assert!(error.contains(message), "{message:?}: {error}");
            assert!(!out.join(MANIFEST).exists(), "{message:?} left a kit");
        };
        refused([arm64, amd64], "another architecture");
        refused([amd64, &inputs.join("missing")], "missing");
        let large = inputs.join("large");
        let mut bytes = fixture::program(Architecture::Arm64);
        bytes.resize(PROGRAM_LIMIT as usize + 1, 0);
        fs::write(&large, bytes).unwrap();
        refused([amd64, &large], "malformed");
    }

    #[test]
    fn a_member_that_is_a_link_is_no_way_to_another_file() {
        let directory = TempDir::new("hamn-helper-kit-");
        let (inputs, out) = (directory.path(), directory.path().join("kit"));
        let paths = Architecture::ALL.map(|architecture| inputs.join(architecture.name()));
        for (path, architecture) in paths.iter().zip(Architecture::ALL) {
            fs::write(path, fixture::program(architecture)).unwrap();
        }
        let others = ["one", "two"].map(|name| inputs.join(name));
        others.iter().for_each(|other| fs::write(other, "of the user").unwrap());
        fs::create_dir(&out).unwrap();
        std::os::unix::fs::symlink(&others[0], out.join("amd64")).unwrap();
        fs::hard_link(&others[1], out.join("arm64")).unwrap();
        let assembled = assemble([&paths[0], &paths[1]], &out);
        assert_eq!(others.map(|other| fs::read_to_string(other).unwrap()), ["of the user"; 2]);
        assembled.unwrap();
        helper_kit::validate(&out, &sha256_file).unwrap();
    }
}
