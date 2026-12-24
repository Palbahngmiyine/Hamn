//! Which files a build may see (requirements.md 12.3, design.md 17.2).
//!
//! The rule of `service_definition_resolve` (host/service/definition.c) for
//! the systems where the C core does not look at files, with the same
//! sentences. Both are tested with tests/host/service_folders.txt; on one
//! computer the two never run beside each other.
//!
//! The caller finds the files. In the order of the C function: it resolves the
//! folder that holds the definition by name (not where a link of that name
//! leads), then the context from there, and asks [`Build::context`]; then it
//! resolves the Dockerfile, [`DEFAULT_DOCKERFILE`] when none is given, from the
//! context, and asks [`Build::dockerfile`]. "Resolved" means absolute, links
//! followed, as `std::fs::canonicalize` gives it. That a context is a folder
//! and a Dockerfile a file is the caller's to check.
//!
//! Paths show less than files do. The C function looks for the home by the
//! identity of the folders (device and inode), so it finds it under a second
//! name too: a bind mount, or `\\localhost\C$\Users` for `C:\Users`. The caller has to
//! compare the identity of the context, and of the Dockerfile's folder, with
//! that of the home and each folder above it as well.
#![cfg_attr(all(target_os = "macos", not(test)), allow(dead_code, reason = "services in an engine use it"))]
use super::system::System;
use std::fmt;

pub const DEFAULT_DOCKERFILE: &str = "Dockerfile";
/// The most bytes of a path in config.yaml (`PROFILE_PATH_CAP` of
/// host/core/profile.h without the NUL).
const STORED_MAX: usize = 1023;

/// Where a definition is; both paths resolved.
#[derive(Clone, Copy, Debug)]
pub struct Build<'a> {
    pub system: System,
    /// The folder of the definition file.
    pub folder: &'a str,
    /// The home of the user, not Hamn's. `None`: it could not be found, and
    /// then every folder could hold it.
    pub home: Option<&'a str>,
}

/// Why a path is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The context is or holds the home, or it cannot be ruled out.
    ContextHoldsHome,
    /// The context is all of a drive or of a network share (Windows).
    ContextIsRoot,
    ContextOutside,
    ContextForm,
    /// The same for the folder that the Dockerfile is in.
    DockerfileBesideHome,
    DockerfileInRoot,
    DockerfileOutside,
    DockerfileForm,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Self::ContextHoldsHome => {
                "spec.image.build.context must not be the home folder or a folder above it: a build would get all of its files"
            }
            Self::ContextIsRoot => {
                "spec.image.build.context must not be a whole drive or network share: a build would get all of its files"
            }
            Self::ContextOutside => "spec.image.build.context must be in the folder of the definition file",
            Self::ContextForm => "spec.image.build.context has a path that cannot be stored",
            Self::DockerfileBesideHome => {
                "spec.image.build.dockerfile must not be directly in the home folder or a folder above it: a build could get all files beside it"
            }
            Self::DockerfileInRoot => {
                "spec.image.build.dockerfile must not be directly in the root of a drive or network share: a build could get all files beside it"
            }
            Self::DockerfileOutside => "spec.image.build.dockerfile must be in the folder of the definition file",
            Self::DockerfileForm => "spec.image.build.dockerfile has a path that cannot be stored",
        })
    }
}

impl Build<'_> {
    /// The path of the context to store and to give to a build.
    pub fn context(&self, resolved: &str) -> Result<String, Refusal> {
        let context = Place::read(self.system, resolved).ok_or(Refusal::ContextForm)?;
        if self.holds_home(&context) {
            return Err(Refusal::ContextHoldsHome);
        }
        if context.names.is_empty() {
            return Err(Refusal::ContextIsRoot);
        }
        if !self.contains(&context) {
            return Err(Refusal::ContextOutside);
        }
        context.stored().ok_or(Refusal::ContextForm)
    }

    /// The path of the Dockerfile. Docker offers every file beside it to the
    /// build as well, so its folder follows the rules of a context.
    pub fn dockerfile(&self, resolved: &str) -> Result<String, Refusal> {
        let file = Place::read(self.system, resolved).ok_or(Refusal::DockerfileForm)?;
        let mut beside = file.clone();
        beside.names.pop().ok_or(Refusal::DockerfileForm)?;
        if self.holds_home(&beside) {
            return Err(Refusal::DockerfileBesideHome);
        }
        if beside.names.is_empty() && self.system == System::Windows {
            return Err(Refusal::DockerfileInRoot);
        }
        if !self.contains(&file) {
            return Err(Refusal::DockerfileOutside);
        }
        file.stored().ok_or(Refusal::DockerfileForm)
    }

    /// Whether the home is in `place` or is it. A difference in case alone is
    /// no reason to send the home away.
    fn holds_home(&self, place: &Place) -> bool {
        let home = self.home.and_then(|home| Place::read(self.system, home));
        let same = |a: &str, b: &str| match self.system {
            System::Linux => a == b,
            System::Windows => a.to_lowercase() == b.to_lowercase(),
        };
        home.is_none_or(|home| place.holds(&home, same))
    }

    /// Whether `place` is in the folder of the definition. Two resolved paths
    /// spell a folder alike, and a folder of Windows can tell case apart, so
    /// names must be equal.
    fn contains(&self, place: &Place) -> bool {
        Place::read(self.system, self.folder).is_some_and(|folder| folder.holds(place, |a, b| a == b))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Root<'a> {
    Slash,
    /// In capitals.
    Drive(char),
    Share(&'a str, &'a str),
}

/// A resolved path in its parts. Shown in the form that is stored: `/a/b`,
/// `C:\a\b` or `\\server\share\a\b`.
#[derive(Clone, Debug)]
struct Place<'a> {
    root: Root<'a>,
    names: Vec<&'a str>,
}

impl<'a> Place<'a> {
    /// `None` for a path that is not resolved, or that would lead elsewhere in
    /// the form that is stored.
    fn read(system: System, path: &'a str) -> Option<Self> {
        let (root, rest, separator) = match system {
            System::Linux => (Root::Slash, path.strip_prefix('/')?, '/'),
            System::Windows => {
                let (root, rest) = Self::windows_root(path)?;
                (root, rest, '\\')
            }
        };
        let names: Vec<_> = if rest.is_empty() { Vec::new() } else { rest.split(separator).collect() };
        let resolved = |name: &&str| match system {
            System::Linux => !matches!(*name, "" | "." | "..") && !name.contains('\0'),
            System::Windows => plain_on_windows(name),
        };
        names.iter().all(resolved).then_some(Self { root, names })
    }

    /// The root of `C:\...`, `\\server\share...` or one of the two with the
    /// prefix `\\?\` that Windows gives resolved paths, and what follows.
    fn windows_root(path: &'a str) -> Option<(Root<'a>, &'a str)> {
        let verbatim = path.strip_prefix(r"\\?\");
        let share = match verbatim {
            Some(rest) => rest.strip_prefix(r"UNC\"),
            None => path.strip_prefix(r"\\"),
        };
        if let Some(rest) = share {
            let (server, rest) = rest.split_once('\\')?;
            let (share, rest) = rest.split_once('\\').unwrap_or((rest, ""));
            // `\\.\` and `\\?\` lead to devices.
            return (plain_on_windows(server) && plain_on_windows(share)).then_some((Root::Share(server, share), rest));
        }
        let path = verbatim.unwrap_or(path);
        let letter = path.chars().next().filter(char::is_ascii_alphabetic)?;
        // Not `C:a`, which depends on the current folder of the drive.
        Some((Root::Drive(letter.to_ascii_uppercase()), path[1..].strip_prefix(r":\")?))
    }

    fn stored(&self) -> Option<String> {
        Some(self.to_string()).filter(|path| path.len() <= STORED_MAX)
    }

    /// Whether `other` is this place or in it.
    fn holds(&self, other: &Place, same: impl Fn(&str, &str) -> bool) -> bool {
        let root = match (&self.root, &other.root) {
            (Root::Share(server, share), Root::Share(other_server, other_share)) => {
                server.to_lowercase() == other_server.to_lowercase()
                    && share.to_lowercase() == other_share.to_lowercase()
            }
            (root, other) => root == other,
        };
        root && self.names.len() <= other.names.len() && self.names.iter().zip(&other.names).all(|(a, b)| same(a, b))
    }
}

impl fmt::Display for Place<'_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self.root {
            Root::Slash => write!(f, "/{}", self.names.join("/")),
            Root::Drive(letter) => write!(f, r"{letter}:\{}", self.names.join(r"\")),
            Root::Share(server, share) => {
                write!(f, r"\\{server}\{share}")?;
                self.names.iter().try_for_each(|name| write!(f, r"\{name}"))
            }
        }
    }
}

/// Whether a name means the same with and without the prefix `\\?\`. Without
/// it Windows drops a dot or blank at the end, takes `/` as a separator, and
/// opens a device for some names, whatever extension they have.
fn plain_on_windows(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    let numbered = |device: &str| {
        stem.strip_prefix(device)
            .is_some_and(|number| matches!(number, "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "\u{b9}" | "\u{b2}" | "\u{b3}"))
    };
    let device = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || numbered("COM")
        || numbered("LPT");
    let special = |character: char| character.is_control() || r#"/\:*?"<>|"#.contains(character);
    !name.is_empty() && !name.ends_with(['.', ' ']) && !name.contains(special) && !device
}

#[cfg(test)]
mod tests {
    use super::{super::random::Random, *};
    use Refusal::*;

    /// The cases that the C test reads too, on files of this computer.
    #[cfg(unix)]
    #[test]
    fn judges_the_shared_cases_like_the_c_core() {
        use std::{fs, os::unix::fs::symlink, path::Path};
        struct Temporary(std::path::PathBuf);
        impl Drop for Temporary {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let made = std::env::temp_dir().join(format!("hamn-service-folders-{}", std::process::id()));
        fs::create_dir(&made).unwrap();
        let _temporary = Temporary(made.clone());
        let home = fs::canonicalize(&made).unwrap();
        // What the caller does around the two decisions, in the C order.
        let resolve = |definition: &str, context: &str, dockerfile: &str| -> Result<(String, String), String> {
            let folder = fs::canonicalize(home.join(definition).parent().unwrap()).unwrap();
            let build = Build { system: System::Linux, folder: folder.to_str().unwrap(), home: home.to_str() };
            let find = |base: &Path, path: &str| fs::canonicalize(base.join(path)).map_err(|_| "No such file".to_owned());
            let context = find(&folder, context)?;
            if !context.is_dir() {
                return Err("not a folder".into());
            }
            let context = build.context(context.to_str().unwrap()).map_err(|refusal| refusal.to_string())?;
            let dockerfile = find(Path::new(&context), if dockerfile == "-" { DEFAULT_DOCKERFILE } else { dockerfile })?;
            if !dockerfile.is_file() {
                return Err("not a file".into());
            }
            let dockerfile = build.dockerfile(dockerfile.to_str().unwrap()).map_err(|refusal| refusal.to_string())?;
            Ok((context, dockerfile))
        };
        let mut cases = 0;
        for line in include_str!("../../../tests/host/service_folders.txt").lines() {
            let words: Vec<_> = line.split(' ').collect();
            match words[..] {
                [""] | ["#", ..] => {}
                ["folder", path] => fs::create_dir(home.join(path)).unwrap(),
                ["file", path] => fs::write(home.join(path), "FROM scratch\n").unwrap(),
                ["link", path, target] => symlink(target, home.join(path)).unwrap(),
                ["takes", definition, context, dockerfile, stored_context, stored_dockerfile] => {
                    let stored = |path: &str| home.join(path).to_str().unwrap().to_owned();
                    let expected = Ok((stored(stored_context), stored(stored_dockerfile)));
                    assert_eq!(resolve(definition, context, dockerfile), expected, "{line}");
                    cases += 1;
                }
                ["refuses", definition, context, dockerfile, ..] => {
                    let why = words[4..].join(" ");
                    let refused = resolve(definition, context, dockerfile).expect_err(line);
                    assert!(!why.is_empty() && refused.contains(&why), "{line}: {refused}");
                    cases += 1;
                }
                _ => panic!("{line}"),
            }
        }
        assert!(cases > 20, "{cases}");
    }

    #[test]
    fn a_home_that_is_unknown_could_be_anywhere() {
        for home in [None, Some(""), Some("home/me"), Some("/home/me/..")] {
            let build = Build { system: System::Linux, folder: "/srv/web", home };
            assert_eq!(build.context("/srv/web"), Err(ContextHoldsHome), "{home:?}");
            assert_eq!(build.dockerfile("/srv/web/Dockerfile"), Err(DockerfileBesideHome), "{home:?}");
        }
    }

    #[test]
    fn a_name_that_only_begins_like_the_folder_is_outside() {
        let build = Build { system: System::Linux, folder: "/srv/web", home: Some("/home/me") };
        assert_eq!(build.context("/srv/web").unwrap(), "/srv/web");
        assert_eq!(build.context("/srv/web/a").unwrap(), "/srv/web/a");
        assert_eq!(build.context("/srv/website"), Err(ContextOutside));
        assert_eq!(build.context("/srv/Web"), Err(ContextOutside));
        assert_eq!(build.context("/srv"), Err(ContextOutside));
        assert_eq!(build.dockerfile("/srv/web.d/Dockerfile"), Err(DockerfileOutside));
        // Beside the home, whose name begins with that of the context.
        let build = Build { system: System::Linux, folder: "/home/m", home: Some("/home/me") };
        assert_eq!(build.context("/home/m").unwrap(), "/home/m");
        // The definition is in "/", which is no context but can have one.
        let build = Build { system: System::Linux, folder: "/", home: Some("/home/me") };
        assert_eq!(build.context("/srv").unwrap(), "/srv");
        assert_eq!(build.context("/"), Err(ContextHoldsHome));
        assert_eq!(build.context("/home"), Err(ContextHoldsHome));
        for unresolved in ["", "srv", "/srv/", "//srv", "/srv/./a", "/srv/../a", "/srv/a\0"] {
            assert_eq!(build.context(unresolved), Err(ContextForm), "{unresolved:?}");
            assert_eq!(build.dockerfile(unresolved), Err(DockerfileForm), "{unresolved:?}");
        }
        assert_eq!(build.dockerfile("/"), Err(DockerfileForm));
    }

    #[test]
    fn a_path_is_as_long_as_config_yaml_takes_it() {
        for (system, folder, prefix) in [(System::Linux, "/srv", "/srv/"), (System::Windows, r"\\?\D:\srv", r"D:\srv\")] {
            let build = Build { system, folder, home: Some(if system == System::Linux { "/home/me" } else { HOME }) };
            // Two bytes in UTF-8 count twice.
            for letter in ["a", "\u{e9}"] {
                let path = |bytes: usize| {
                    let rest = bytes - prefix.len();
                    format!("{prefix}{}{}", "b".repeat(rest % letter.len()), letter.repeat(rest / letter.len()))
                };
                assert_eq!(path(1023).len(), 1023);
                assert_eq!(build.context(&path(1023)).unwrap(), path(1023));
                assert_eq!(build.context(&path(1024)), Err(ContextForm));
                assert_eq!(build.dockerfile(&path(1023)).unwrap(), path(1023));
                assert_eq!(build.dockerfile(&path(1024)), Err(DockerfileForm));
            }
        }
    }

    const HOME: &str = r"\\?\C:\Users\me";

    fn windows(folder: &str) -> Build<'_> {
        Build { system: System::Windows, folder, home: Some(HOME) }
    }

    /// Requirement 12.3 as "OS별 적용" has it for Windows: the folder of the
    /// definition, the context, and what is stored or why not.
    #[test]
    fn windows_refuses_the_home_and_whole_drives_and_shares() {
        let table: &[(&str, &str, Result<&str, Refusal>)] = &[
            (r"\\?\C:\Users\me\app", r"\\?\C:\Users\me\app", Ok(r"C:\Users\me\app")),
            (r"\\?\C:\Users\me\app", r"\\?\C:\Users\me\app\web", Ok(r"C:\Users\me\app\web")),
            (r"C:\Users\me\app", r"\\?\C:\Users\me\app\web", Ok(r"C:\Users\me\app\web")),
            (r"\\?\c:\Users\me\app", r"\\?\C:\Users\me\app\web", Ok(r"C:\Users\me\app\web")),
            (r"\\?\C:\proj", r"\\?\C:\project", Err(ContextOutside)),
            (r"\\?\C:\proj", r"\\?\D:\proj", Err(ContextOutside)),
            // A folder can tell case apart (WSL sets that).
            (r"\\?\C:\proj", r"\\?\C:\Proj", Err(ContextOutside)),
            (r"\\?\C:\Users\me", r"\\?\C:\Users\me", Err(ContextHoldsHome)),
            (r"\\?\C:\Users", r"\\?\C:\Users", Err(ContextHoldsHome)),
            (r"\\?\C:\USERS\ME", r"\\?\C:\USERS\ME", Err(ContextHoldsHome)),
            (r"\\?\C:\", r"\\?\C:\", Err(ContextHoldsHome)),
            (r"\\?\D:\", r"\\?\D:\", Err(ContextIsRoot)),
            (r"\\?\D:\", r"\\?\D:\web", Ok(r"D:\web")),
            (r"\\?\C:\Users\me", r"\\?\C:\Users\me\app", Ok(r"C:\Users\me\app")),
            (r"\\?\C:\Users\me2", r"\\?\C:\Users\me2", Ok(r"C:\Users\me2")),
            (r"\\?\UNC\nas\work", r"\\?\UNC\nas\work", Err(ContextIsRoot)),
            (r"\\nas\work", r"\\nas\work\", Err(ContextIsRoot)),
            (r"\\?\UNC\nas\work", r"\\?\UNC\nas\work\web", Ok(r"\\nas\work\web")),
            (r"\\nas\work\web", r"\\?\UNC\NAS\Work\web", Ok(r"\\NAS\Work\web")),
            (r"\\?\UNC\nas\work", r"\\?\UNC\nas\other\web", Err(ContextOutside)),
            (r"\\?\UNC\nas\work", r"\\?\UNC\nas2\work\web", Err(ContextOutside)),
            (r"\\?\UNC\wsl.localhost\Ubuntu\srv", r"\\?\UNC\wsl.localhost\Ubuntu\srv", Ok(r"\\wsl.localhost\Ubuntu\srv")),
        ];
        for &(folder, context, expected) in table {
            assert_eq!(windows(folder).context(context), expected.map(str::to_owned), "{folder} {context}");
        }
    }

    #[test]
    fn windows_judges_the_folder_beside_a_dockerfile() {
        let table: &[(&str, &str, Result<&str, Refusal>)] = &[
            (r"\\?\D:\web", r"\\?\D:\web\Dockerfile", Ok(r"D:\web\Dockerfile")),
            (r"\\?\C:\Users\me", r"\\?\C:\Users\me\Dockerfile", Err(DockerfileBesideHome)),
            (r"\\?\C:\", r"\\?\C:\users\Dockerfile", Err(DockerfileBesideHome)),
            (r"\\?\C:\", r"\\?\C:\Dockerfile", Err(DockerfileBesideHome)),
            (r"\\?\D:\", r"\\?\D:\Dockerfile", Err(DockerfileInRoot)),
            (r"\\?\UNC\nas\work", r"\\?\UNC\nas\work\Dockerfile", Err(DockerfileInRoot)),
            (r"\\?\D:\web", r"\\?\D:\other\Dockerfile", Err(DockerfileOutside)),
            (r"\\?\D:\web", r"\\?\D:\", Err(DockerfileForm)),
        ];
        for &(folder, dockerfile, expected) in table {
            assert_eq!(windows(folder).dockerfile(dockerfile), expected.map(str::to_owned), "{folder} {dockerfile}");
        }
        let default = format!(r"\\?\D:\web\{DEFAULT_DOCKERFILE}");
        assert_eq!(windows(r"\\?\D:\web").dockerfile(&default).unwrap(), r"D:\web\Dockerfile");
    }

    /// None of these is what Windows gives for a resolved path that may be
    /// used without its prefix.
    #[test]
    fn windows_paths_that_could_lead_elsewhere_are_refused() {
        for bad in [
            "", "web", r"\web", r"C:", r"C:web", r"\\?\C:", "C:/web", r"C:\web/a", r"/srv/web", r"\\", r"\\nas", r"\\nas\",
            r"\\.\pipe\docker_engine", r"\\.\C:\web", r"\\?\Volume{1}\web", r"\\?\UNC\nas", r"\\?\GLOBALROOT\Device\a",
            r"\??\C:\web", r"C:\web\", r"C:\\web", r"C:\web\..\a", r"C:\web\.", r"\\?\C:\web.", r"\\?\C:\web \a", r"C:\web:stream",
            r"\\?\C:\nul", r"\\?\C:\Con.txt", r"\\?\C:\a\COM1", r"\\?\C:\a\lpt9.log\b", r"C:\con .x", r"C:\a*", "C:\\a\0", r"é:\web",
            r"1:\web", r"\\?\\C:\web",
        ] {
            assert_eq!(windows(r"C:\").context(bad), Err(ContextForm), "{bad:?}");
        }
        for good in [r"C:\console", r"C:\com10", r"C:\nul_", r"C:\.git", r"C:\a b", r"C:\한글"] {
            assert_eq!(windows(r"C:\").context(good).unwrap(), good);
        }
    }

    /// Whatever the paths are: no panic, and what is taken is in the folder,
    /// does not hold the home, and reads back as the same place.
    #[test]
    fn what_is_taken_keeps_the_rules_whatever_the_paths_are() {
        let mut random = Random(20261223);
        let paths = [
            (System::Linux, ["/srv/web", "/srv/web/app", "/home/me", "/home/me/app", "/"]),
            (System::Windows, [r"\\?\C:\Users\me", r"\\?\C:\Users\me\app", r"C:\Users\me\app\web", r"\\nas\work\web", r"\\?\D:\"]),
        ];
        let mut taken = 0;
        for _ in 0..100_000 {
            let (system, paths) = random.pick(&paths);
            let mut path = || {
                let path = random.pick(paths).as_bytes();
                let path = if random.below(2) == 0 { path.to_vec() } else { random.mutate(path) };
                String::from_utf8_lossy(&path).into_owned()
            };
            let (folder, home, context) = (path(), path(), path());
            let build = Build { system: *system, folder: &folder, home: Some(&home) };
            let _ = build.dockerfile(&context);
            let Ok(stored) = build.context(&context) else { continue };
            taken += 1;
            assert_eq!(build.context(&stored).as_ref(), Ok(&stored));
            let separator = if *system == System::Linux { '/' } else { '\\' };
            let inside = |outer: &str, inner: &str| {
                let outer = Place::read(*system, outer).unwrap().to_string().to_lowercase();
                let inner = Place::read(*system, inner).unwrap().to_string().to_lowercase();
                inner == outer || inner.starts_with(&format!("{}{separator}", outer.trim_end_matches(separator)))
            };
            assert!(inside(&folder, &stored), "{stored} in {folder}");
            assert!(!inside(&stored, &home), "{stored} holds {home}");
        }
        assert!(taken > 1000, "{taken}");
    }
}
