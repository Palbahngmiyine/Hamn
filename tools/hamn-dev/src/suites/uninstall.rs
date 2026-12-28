//! Managed uninstall requires an exact confirmation and preserves every
//! foreign or unsafe path. Installs use the native installer in owned
//! homes; no VM is started.
use crate::runner::{self, case};
use crate::support::real_cli;
use crate::support::tmp::TempDir;
use crate::support::upgrade::{self, Output};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

pub fn main(filters: &[String]) -> ExitCode {
    runner::run(
        "uninstall",
        "uninstall confirmation and managed-path safety",
        vec![
            case(
                "confirmation_is_exact_and_yes_removes_only_the_managed_install",
                confirmation_is_exact_and_yes_removes_only_the_managed_install,
            ),
            case("symlinked_runtime_root_is_never_followed", symlinked_runtime_root_is_never_followed),
            case("empty_data_marker_is_not_ownership_evidence", empty_data_marker_is_not_ownership_evidence),
            case("services_are_unregistered_before_their_files_go", services_are_unregistered_before_their_files_go),
        ],
        filters,
    )
}

const RUN: Duration = Duration::from_secs(60);

/// One owned install with runtime data: a profile disk and a cached image.
struct Install {
    home: PathBuf,
    bindir: PathBuf,
    datadir: PathBuf,
    /// The folder of a launchctl that writes its arguments to `calls` and
    /// knows no service, or, while `stuck` is there, cannot tell.
    launchctl: PathBuf,
    _directory: TempDir,
}

impl Install {
    fn new(name: &str) -> Self {
        let directory = TempDir::new("hamn-uninstall-");
        let root = fs::canonicalize(directory.path()).unwrap();
        let (home, bindir, datadir) = (
            root.join(format!("{name}-home")),
            root.join(format!("{name}-bin")),
            root.join(format!("{name}-share/hamn/src")),
        );
        fs::create_dir_all(home.join(".hamn/default")).unwrap();
        fs::create_dir_all(home.join(".hamn/cache")).unwrap();
        fs::File::create(home.join(".hamn/default/disk.img")).unwrap().set_len(4096).unwrap();
        fs::write(home.join(".hamn/cache/image"), "cached-image\n").unwrap();
        let hamn = crate::support::hamn();
        upgrade::install(&hamn, &hamn, &bindir, &datadir, &home);
        let launchctl = root.join(format!("{name}-launchctl"));
        fs::create_dir(&launchctl).unwrap();
        let program = launchctl.join("launchctl");
        let text = "#!/bin/sh\nd=${0%/*}\necho \"$*\" >>\"$d/calls\"\n[ ! -e \"$d/stuck\" ] || exit 1\nexit 113\n";
        fs::write(&program, text).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        Self { home, bindir, datadir, launchctl, _directory: directory }
    }

    /// `hamn --headless system uninstall ARGS...` through the managed link,
    /// with `answer` on standard input (`None`: an empty standard input).
    fn uninstall(&self, args: &[&str], answer: Option<&str>) -> Output {
        let mut arguments = vec!["system", "uninstall"];
        arguments.extend(args);
        self.run(&arguments, answer)
    }

    /// `hamn --headless ARGS...` with the test's launchctl, which must be the
    /// only one that this HOME ever reaches.
    fn run(&self, args: &[&str], answer: Option<&str>) -> Output {
        let mut command = Command::new(self.bindir.join("hamn"));
        command
            .arg("--headless")
            .args(args)
            .env("PATH", format!("{}:/usr/bin:/bin", self.launchctl.display()))
            .env("HOME", &self.home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("uninstall");
        let mut input = child.stdin.take().unwrap();
        if let Some(answer) = answer {
            // A command that exits before reading closes its standard input.
            let _ = input.write_all(format!("{answer}\n").as_bytes());
        }
        drop(input);
        real_cli::communicate(child, RUN)
    }

    fn calls(&self) -> String {
        fs::read_to_string(self.launchctl.join("calls")).unwrap_or_default()
    }

    fn intact(&self) -> bool {
        self.home.join(".hamn").is_dir()
            && fs::symlink_metadata(self.bindir.join("hamn")).is_ok_and(|m| m.file_type().is_symlink())
            && self.datadir.is_dir()
    }
}

fn data_lock(datadir: &Path) -> PathBuf {
    datadir.parent().unwrap().join(format!(".{}.hamn-install.lock", datadir.file_name().unwrap().to_str().unwrap()))
}

fn confirmation_is_exact_and_yes_removes_only_the_managed_install() {
    let install = Install::new("managed");
    // n, uppercase Y, and end of input preserve runtime data and install files.
    for answer in [Some("n"), Some("Y"), None] {
        let result = install.uninstall(&[], answer);
        assert_ne!(result.returncode, 0, "uninstall accepted {answer:?}");
        assert!(install.intact(), "uninstall changed data after {answer:?}");
        if answer == Some("n") {
            assert!(result.stdout().contains("\"code\":\"invalidRequest\""), "{}", result.stdout());
        }
    }
    // --yes removes only the proven installation and the Hamn runtime.
    let result = install.uninstall(&["--yes"], None);
    assert_eq!(result.returncode, 0, "{} {}", result.stdout(), result.stderr());
    assert!(result.stdout().contains("\"completed\":true"), "{}", result.stdout());
    assert!(!install.home.join(".hamn").exists());
    assert_eq!(install.calls(), "", "launchctl was called without any service");
    assert!(fs::symlink_metadata(install.bindir.join("hamn")).is_err());
    assert!(!install.datadir.exists(), "confirmed uninstall left managed files behind");
    assert!(
        !install.bindir.join(".hamn-install.lock").exists() && !data_lock(&install.datadir).exists(),
        "confirmed uninstall left managed install locks behind"
    );
}

fn symlinked_runtime_root_is_never_followed() {
    let install = Install::new("unsafe");
    let victim = install.home.parent().unwrap().join("victim");
    fs::create_dir(&victim).unwrap();
    fs::write(victim.join("keep"), "keep\n").unwrap();
    fs::remove_dir_all(install.home.join(".hamn")).unwrap();
    std::os::unix::fs::symlink(&victim, install.home.join(".hamn")).unwrap();
    let result = install.uninstall(&["--yes"], Some("y"));
    assert_ne!(result.returncode, 0, "uninstall accepted a symlinked runtime root");
    assert!(result.stdout().contains("refusing unsafe Hamn runtime path"), "{}", result.stdout());
    assert_eq!(fs::read_to_string(victim.join("keep")).unwrap(), "keep\n");
    assert!(fs::symlink_metadata(install.home.join(".hamn")).unwrap().file_type().is_symlink());
    assert!(
        fs::symlink_metadata(install.bindir.join("hamn")).unwrap().file_type().is_symlink() && install.datadir.is_dir()
    );
}

/// An empty (pre-release) data marker is not ownership evidence: uninstall
/// refuses the root and removes nothing.
fn empty_data_marker_is_not_ownership_evidence() {
    let install = Install::new("empty-marker");
    fs::write(install.datadir.join(".hamn-managed"), "").unwrap();
    let result = install.uninstall(&["--yes"], None);
    assert_ne!(result.returncode, 0, "uninstall accepted an empty data marker");
    assert!(result.stdout().contains("refusing unmanaged or unsafe installation root"), "{}", result.stdout());
    assert!(install.intact(), "a refused uninstall changed the installation");
    assert_eq!(fs::metadata(install.datadir.join(".hamn-managed")).unwrap().len(), 0);
}

/// launchd would go on starting a service whose files are gone, so every
/// registration ends first, and when that cannot be told nothing is removed.
/// Files of another HOME stay.
fn services_are_unregistered_before_their_files_go() {
    let install = Install::new("services");
    let web = install.home.join(".hamn/web");
    fs::create_dir(&web).unwrap();
    fs::set_permissions(install.home.join(".hamn"), fs::Permissions::from_mode(0o700)).unwrap();
    // Its kind is enough: a definition that cannot be read has a job as well.
    fs::write(web.join("config.yaml"), "kind: Service\nport: [\n").unwrap();
    install.run(&["vm", "stop", "--profile", "web", "--yes"], None);
    let calls = install.calls();
    let label = calls.split_whitespace().find_map(|word| word.rsplit_once('/')).expect("no launchctl call").1.to_string();
    assert!(label.starts_with("dev.hamn.service.") && label.ends_with(".web"), "{calls}");
    // `ghost` is known only by its file.
    let ghost = label.replace(".web", ".ghost");
    let agents = install.home.join("Library/LaunchAgents");
    fs::create_dir_all(&agents).unwrap();
    let (own, other) = (agents.join(format!("{ghost}.plist")), agents.join("dev.hamn.service.00000000.web.plist"));
    fs::write(&own, "").unwrap();
    fs::write(&other, "").unwrap();

    // A damaged list may name a service that nothing else names: said, not guessed.
    let list = install.home.join(".hamn/.services.json");
    fs::write(&list, "{").unwrap();
    let result = install.uninstall(&["--yes"], None);
    assert_ne!(result.returncode, 0, "uninstall ignored a damaged list of services");
    assert!(result.stdout().contains("remove ~/.hamn/.services.json"), "{}", result.stdout());
    assert!(install.intact() && web.is_dir() && own.exists());
    fs::remove_file(&list).unwrap();

    fs::write(install.launchctl.join("stuck"), "").unwrap();
    let result = install.uninstall(&["--yes"], None);
    assert_ne!(result.returncode, 0, "uninstall ignored a service in an unknown state");
    assert!(result.stdout().contains("nothing was removed"), "{}", result.stdout());
    assert!(install.intact() && web.is_dir());

    fs::remove_file(install.launchctl.join("stuck")).unwrap();
    fs::remove_file(install.launchctl.join("calls")).unwrap();
    let result = install.uninstall(&["--yes"], None);
    assert_eq!(result.returncode, 0, "{} {}", result.stdout(), result.stderr());
    let calls = install.calls();
    assert!(calls.contains(&label) && calls.contains(&ghost) && !calls.contains(".default"), "{calls}");
    assert!(!install.home.join(".hamn").exists() && !own.exists() && other.exists());
}
