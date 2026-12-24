//! The files that `image.build` names, as they are on this computer. The rule
//! is that of `policy::folders`; here are the disk and what only it can tell:
//! that two paths are one folder.
use super::{
    policy::{
        Definition, Field,
        folders::{Build, DEFAULT_DOCKERFILE, Refusal},
        system::System,
    },
    wake,
};
use crate::model::{Failure, Result};
use std::{
    fs, io,
    path::{Path, PathBuf},
};

/// Writes the resolved paths of the context and of the Dockerfile into the
/// definition, or refuses them (requirement 12.3). Nothing without
/// `image.build`. `folder`: the one that holds the name of the definition file.
/// `home`: of the user. Later changes of the files are not seen: this is against
/// mistakes.
pub fn resolve(definition: &mut Definition, folder: &Path, home: Option<&Path>, system: System) -> Result<()> {
    let [context, dockerfile] = ["image.build.context", "image.build.dockerfile"].map(|key| {
        Field::named(key).expect("a key of the definition")
    });
    let Some(given) = definition.string(context).map(str::to_owned) else { return Ok(()) };
    let home = home.and_then(|home| fs::canonicalize(home).ok());
    let folder = fs::canonicalize(folder)
        .map_err(|error| invalid(format!("cannot resolve the folder of the definition: {error}")))?;
    let build = Build { system, folder: text(&folder)?, home: home.as_deref().and_then(Path::to_str) };

    let resolved = found("context", &folder, &given)?;
    if !resolved.is_dir() {
        return Err(invalid("spec.image.build.context is not a folder"));
    }
    if holds(&resolved, home.as_deref()) {
        return Err(invalid(Refusal::ContextHoldsHome));
    }
    let stored = build.context(text(&resolved)?).map_err(invalid)?;
    let given = definition.string(dockerfile).unwrap_or(DEFAULT_DOCKERFILE).to_owned();
    let file = found("dockerfile", &resolved, &given)?;
    if !file.is_file() {
        return Err(invalid("spec.image.build.dockerfile is not a file"));
    }
    if file.parent().is_none_or(|beside| holds(beside, home.as_deref())) {
        return Err(invalid(Refusal::DockerfileBesideHome));
    }
    let file = build.dockerfile(text(&file)?).map_err(invalid)?;
    definition.set(context, &stored).map_err(wake::not_valid)?;
    definition.set(dockerfile, &file).map_err(wake::not_valid)
}
fn invalid(why: impl ToString) -> Failure {
    Failure::new("configurationInvalid", why)
}
fn text(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| invalid(format!("{} is not UTF-8", path.display())))
}
fn found(key: &str, base: &Path, given: &str) -> Result<PathBuf> {
    fs::canonicalize(base.join(given)).map_err(|error| invalid(format!("spec.image.build.{key}: {given}: {error}")))
}
/// Whether the home is in `folder` or is it, under whatever name; also when that
/// cannot be told.
fn holds(folder: &Path, home: Option<&Path>) -> bool {
    let Some((home, folder)) = home.zip(identity(folder).ok()) else { return true };
    home.ancestors().any(|above| identity(above).is_ok_and(|above| above == folder))
}
#[cfg(unix)]
fn identity(path: &Path) -> io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let found = fs::metadata(path)?;
    Ok((found.dev(), found.ino()))
}
#[cfg(windows)]
fn identity(path: &Path) -> io::Result<(u64, u64)> {
    crate::private_files::windows_files::identity(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::service::{policy::Host, store::TestHome};

    fn definition(image: &str) -> Definition {
        let text = format!(
            "apiVersion: hamn/v1\nkind: Service\nmetadata: {{name: web}}\nspec:\n  image: {{profile: default, {image}}}\n  \
             port: 80\n  cpus: 1\n  memoryMiB: 128\n  rootGiB: 1\n"
        );
        Definition::parse(Host::Posix, text.as_bytes()).unwrap()
    }

    /// The cases that the C test reads too, on files of this computer.
    #[test]
    fn judges_the_shared_cases_like_the_c_core() {
        let made = TestHome::new("folders");
        let home = fs::canonicalize(&made.path).unwrap();
        let resolved = |file: &str, context: &str, dockerfile: &str| -> Result<(PathBuf, PathBuf)> {
            let dockerfile = if dockerfile == "-" { String::new() } else { format!(", dockerfile: {dockerfile:?}") };
            let mut definition = definition(&format!("build: {{context: {context:?}{dockerfile}}}"));
            resolve(&mut definition, home.join(file).parent().unwrap(), Some(&home), System::Linux)?;
            let build = crate::service::spec::source(&definition).build.unwrap();
            Ok((build.context, build.dockerfile))
        };
        let mut cases = 0;
        for line in include_str!("../../tests/host/service_folders.txt").lines() {
            let words: Vec<_> = line.split(' ').collect();
            match words[..] {
                [""] | ["#", ..] => {}
                ["folder", path] => fs::create_dir(home.join(path)).unwrap(),
                ["file", path] => fs::write(home.join(path), "FROM scratch\n").unwrap(),
                ["link", path, target] => std::os::unix::fs::symlink(target, home.join(path)).unwrap(),
                ["takes", file, context, dockerfile, stored_context, stored_dockerfile] => {
                    let expected = (home.join(stored_context), home.join(stored_dockerfile));
                    assert_eq!(resolved(file, context, dockerfile).unwrap(), expected, "{line}");
                    cases += 1;
                }
                ["refuses", file, context, dockerfile, ..] => {
                    let why = words[4..].join(" ");
                    let refused = resolved(file, context, dockerfile).expect_err(line);
                    assert_eq!(refused.code, "configurationInvalid", "{line}");
                    assert!(!why.is_empty() && refused.message.contains(&why), "{line}: {}", refused.message);
                    cases += 1;
                }
                _ => panic!("{line}"),
            }
        }
        assert!(cases > 20, "{cases}");
        // Without a build there is no folder to look at.
        resolve(&mut definition("reference: a"), Path::new("/no/such/folder"), None, System::Linux).unwrap();
    }

    /// As through a bind mount: the paths differ and the folder is the same.
    #[test]
    fn the_home_is_known_by_its_identity() {
        let test = TestHome::new("identity");
        let (home, other) = (test.path.join("home"), test.path.join("other"));
        fs::create_dir(&home).unwrap();
        fs::create_dir(&other).unwrap();
        let again = test.path.join("again");
        std::os::unix::fs::symlink(&home, &again).unwrap();
        for (folder, held) in [(&home, true), (&again, true), (&test.path, true), (&other, false)] {
            assert_eq!(holds(folder, Some(&home)), held, "{}", folder.display());
        }
        assert!(holds(&other, None) && holds(&test.path.join("none"), Some(&home)));
    }
}
