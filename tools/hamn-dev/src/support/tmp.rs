//! Private temporary directories removed when dropped. One that cannot be
//! removed fails the test, or is named beside the failure under way.
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

pub struct TempDir(PathBuf);

impl TempDir {
    /// Creates `<parent>/<prefix><unique>` with mode 0700.
    pub fn new_in(parent: &Path, prefix: &str) -> Self {
        for attempt in 0..1000u32 {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.subsec_nanos());
            let path = parent.join(format!("{prefix}{}-{nanos:08x}{attempt:03x}", std::process::id()));
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("{}: {error}", path.display()),
            }
        }
        panic!("cannot create a unique directory in {}", parent.display());
    }

    /// Creates a directory under /tmp, whose short path keeps Unix socket
    /// paths below their length limit.
    pub fn new(prefix: &str) -> Self {
        Self::new_in(Path::new("/tmp"), prefix)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // One that the test removed itself is no failure. The path decides, as
        // an entry that vanishes meanwhile gives the same error.
        let Err(error) = fs::remove_dir_all(&self.0) else { return };
        if fs::symlink_metadata(&self.0).is_err_and(|missing| missing.kind() == std::io::ErrorKind::NotFound) {
            return;
        }
        let message = format!("cannot remove {}: {error}", self.0.display());
        if std::thread::panicking() {
            eprintln!("{message}");
        } else {
            panic!("{message}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};

    /// A directory whose entry cannot be removed, below `parent`.
    fn sealed(parent: &Path) -> (TempDir, PathBuf) {
        let directory = TempDir::new_in(parent, "sealed-");
        let inner = directory.path().join("inner");
        fs::create_dir(&inner).unwrap();
        fs::write(inner.join("file"), "x").unwrap();
        fs::set_permissions(&inner, fs::Permissions::from_mode(0o500)).unwrap();
        (directory, inner)
    }

    #[test]
    fn what_cannot_be_removed_is_a_failure() {
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return; // Root removes it.
        }
        let parent = TempDir::new("hamn-tmp-");
        let (directory, inner) = sealed(parent.path());
        let path = directory.path().to_owned();
        let failure = catch_unwind(AssertUnwindSafe(|| drop(directory)));
        // A failure that is under way stays the one that is told; a second
        // panic would end the process here.
        let (second, second_inner) = sealed(parent.path());
        let first_failure = catch_unwind(AssertUnwindSafe(move || {
            let _second = second;
            panic!("the first failure");
        }));
        for inner in [&inner, &second_inner] {
            fs::set_permissions(inner, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let failure = failure.expect_err("a folder that stayed was not reported");
        let message = failure.downcast_ref::<String>().unwrap();
        assert!(message.contains(path.to_str().unwrap()), "{message}");
        assert_eq!(first_failure.unwrap_err().downcast_ref::<&str>(), Some(&"the first failure"));
    }

    #[test]
    fn a_directory_that_is_gone_is_no_failure() {
        let directory = TempDir::new("hamn-tmp-");
        fs::remove_dir(directory.path()).unwrap();
    }
}
