//! `publish STABLE_TAG RC_TAG COMMIT INPUT_DIR OUTPUT_DIR`: promotes exact
//! GitHub-hosted candidate bytes without rebuilding them or using a
//! long-lived release key. The release workflow verifies the GitHub
//! attestations of these inputs separately, before this driver runs.
//!
//! Arguments: the stable tag `vX.Y.Z` and its candidate tag `vX.Y.Z-rc.N`
//! (each number `[0-9]+`); `COMMIT`, a ref naming the release commit in the
//! checkout of the working directory; `INPUT_DIR`, holding `hamn-candidate/`
//! (exactly the candidate files) and `hamn-evidence/` (the hosted evidence,
//! `guest-image-size-report.json` and, from the release workflow,
//! [`ACCEPTED_MANIFEST`]); and `OUTPUT_DIR`, an existing empty directory.
//! Environment:
//! - `HAMN_RELEASE_PROVENANCE`: `workflow` (unset or empty) requires the run
//!   that recorded the hosted evidence, as positive decimal
//!   `HAMN_EXPECTED_WORKFLOW_RUN` and `HAMN_EXPECTED_WORKFLOW_ATTEMPT`;
//!   `solo-local` takes neither, expects evidence recorded as `local`, and
//!   is refused when `GITHUB_ACTIONS=true`.
//! - `HAMN_RELEASE_REPOSITORY` (`owner/repository`) makes the artifact URLs
//!   that repository's GitHub Release downloads for the stable tag; without
//!   it, `HAMN_RELEASE_BASE_URL` (HTTPS) is their base.
//! - `HAMN_TEST_RELEASE_SIZE_BUDGET` replaces the reviewed
//!   `guest/image/release-size-budget.json`, for tests only: it requires
//!   `HAMN_RELEASE_ALLOW_LOCAL=1` and an empty `GITHUB_ACTIONS`.
//!
//! Effects: nothing is written to OUTPUT_DIR until every input is checked:
//! the candidate files are owned, single-link regular files matching
//! `SHA256SUMS`; the hosted evidence binds them to COMMIT and the expected
//! run ([`verify_hosted`]); and `guest/build/hamn-image-tool
//! verify-release-size`, which `make -C guest image-tool` builds into the
//! checkout, accepts the guest image, its size report and the budget for
//! COMMIT. OUTPUT_DIR then receives the schema 3 update manifest, which the
//! candidate's own `hamn` must accept (see below), then copies of
//! candidate.json, SHA256SUMS and the hosted evidence and `promoted-from-rc`
//! (the candidate tag), each mode 0644. When the manifest is not shown to be
//! accepted, it stays in OUTPUT_DIR and nothing else is written; the release
//! workflow publishes nothing from a failed run. Every child runs under a
//! deadline with our environment plus `LC_ALL=C` (see [`super::checkout`]).
//!
//! Manifest acceptance: the candidate host archive must hold exactly one
//! `ROOT/bin/hamn` (`tar -tzf`, bsdtar or GNU tar). That client is a
//! darwin-arm64 executable, so
//! - on macOS, publish runs it on the generated manifest, and an
//!   [`ACCEPTED_MANIFEST`] in `hamn-evidence/`, if there is one, must also be
//!   an owned, single-link regular file with exactly the manifest's bytes;
//! - on any other host (the release workflow publishes on Linux), that file
//!   is required and must hold exactly the manifest's bytes. The candidate
//!   job wrote it with `validate-manifest` below once the client had
//!   accepted those bytes, and the workflow verified its attestation (from
//!   this workflow, at COMMIT, on a GitHub-hosted runner) before publishing.
//!
//! `validate-manifest STABLE_TAG COMMIT CANDIDATE_DIR OUTPUT_FILE` (run on
//! macOS, in the candidate job): records that the candidate's own client
//! accepts the update manifest that `publish` will generate. STABLE_TAG is
//! `vX.Y.Z`; COMMIT must name the checked-out commit; CANDIDATE_DIR is a
//! directory, not a link, whose candidate.json, SHA256SUMS, host archive and
//! guest image are owned, single-link regular files matching `SHA256SUMS`,
//! and whose candidate.json names STABLE_TAG (its version and a candidate
//! tag of it), COMMIT and COMMIT's source tree; OUTPUT_FILE must not exist.
//! The artifact base comes from the same environment as `publish`'s. The
//! manifest is generated in a private temporary directory and the client
//! runs on it there; only then does OUTPUT_FILE receive exactly those bytes,
//! mode 0644. On any failure OUTPUT_FILE is not written, and the temporary
//! directory is removed either way.
use super::checkout::{Checkout, environment, existing_directory, is_positive_decimal, variable};
use super::files::{Workspace, copy_new, owned_regular, read_json, set_mode, write_new};
use super::hosted::{Promotion, checksums_match, verify_hosted, write_manifest};
use super::process::{self, Spec};
use super::syntax::{is_artifact_name, is_digits, is_repository};
use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const USAGE: &str = "usage: hamn-dev release publish vX.Y.Z vX.Y.Z-rc.N COMMIT INPUT_DIR OUTPUT_DIR";
const VALIDATE_USAGE: &str = "usage: hamn-dev release validate-manifest vX.Y.Z COMMIT CANDIDATE_DIR OUTPUT_FILE";
/// The candidate job's record of the update manifest that the candidate's
/// own client accepted, in INPUT_DIR's `hamn-evidence/`.
pub const ACCEPTED_MANIFEST: &str = "candidate-manifest-v3.json";
/// Building the small C image tool from source.
const MAKE_TIMEOUT: Duration = Duration::from_secs(600);
/// Hashing and checking a guest image below the 2 GiB release asset limit.
const SIZE_TIMEOUT: Duration = Duration::from_secs(1800);
const TAR_TIMEOUT: Duration = Duration::from_secs(600);
/// The candidate client only parses the manifest.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(120);

/// Reads one environment variable; unset reads as empty.
type Lookup<'a> = &'a dyn Fn(&str) -> Result<String, String>;

/// `publish`; see the module documentation.
pub fn publish(args: &[String]) -> Result<(), String> {
    promote(args, &variable).map_err(|error| format!("hamn publish: {error}"))
}

/// `validate-manifest`; see the module documentation.
pub fn validate_manifest_command(args: &[String]) -> Result<(), String> {
    record_acceptance(args, &variable).map_err(|error| format!("hamn validate-manifest: {error}"))
}

/// The arguments and environment, checked before any file is read.
#[derive(Debug, PartialEq, Eq)]
struct Request<'a> {
    stable_tag: &'a str,
    candidate_tag: &'a str,
    reference: &'a str,
    input_dir: &'a str,
    output_dir: &'a str,
    /// The workflow run and attempt the hosted evidence must name.
    run: String,
    attempt: String,
    base_url: String,
}

fn request<'a>(args: &'a [String], lookup: Lookup) -> Result<Request<'a>, String> {
    let [stable_tag, candidate_tag, reference, input_dir, output_dir] = args else {
        return Err(USAGE.into());
    };
    if args.iter().any(String::is_empty) {
        return Err(USAGE.into());
    }
    if !is_release_tag(stable_tag) {
        return Err("stable tag is invalid".into());
    }
    if !is_candidate_of(candidate_tag, stable_tag) {
        return Err("RC tag does not correspond to the stable tag".into());
    }
    let (run, attempt) = expected_run(lookup)?;
    let base_url = base_url(stable_tag, lookup)?;
    Ok(Request { stable_tag, candidate_tag, reference, input_dir, output_dir, run, attempt, base_url })
}

/// `v[0-9]+.[0-9]+.[0-9]+`; numbers need not be canonical here (the
/// candidate client rejects a manifest whose version is not).
fn is_release_tag(tag: &str) -> bool {
    let numbers: Vec<&str> = tag.strip_prefix('v').map_or_else(Vec::new, |version| version.split('.').collect());
    numbers.len() == 3 && numbers.iter().all(|number| is_digits(number))
}

/// `STABLE_TAG-rc.[0-9]+`, with STABLE_TAG taken literally.
fn is_candidate_of(candidate_tag: &str, stable_tag: &str) -> bool {
    candidate_tag.strip_prefix(stable_tag).and_then(|rest| rest.strip_prefix("-rc.")).is_some_and(is_digits)
}

/// The workflow run and attempt that recorded the hosted evidence: the
/// expected positive decimals, or `local` for solo-local provenance.
fn expected_run(lookup: Lookup) -> Result<(String, String), String> {
    let run = lookup("HAMN_EXPECTED_WORKFLOW_RUN")?;
    let attempt = lookup("HAMN_EXPECTED_WORKFLOW_ATTEMPT")?;
    match lookup("HAMN_RELEASE_PROVENANCE")?.as_str() {
        "" | "workflow" => {
            if !is_positive_decimal(&run) {
                return Err("HAMN_EXPECTED_WORKFLOW_RUN must be a positive decimal run ID".into());
            }
            if !is_positive_decimal(&attempt) {
                return Err("HAMN_EXPECTED_WORKFLOW_ATTEMPT must be a positive decimal attempt".into());
            }
            Ok((run, attempt))
        }
        "solo-local" => {
            if lookup("GITHUB_ACTIONS")? == "true" {
                return Err("solo-local provenance is unavailable inside GitHub Actions".into());
            }
            if !run.is_empty() || !attempt.is_empty() {
                return Err("solo-local provenance must not accept workflow run inputs".into());
            }
            Ok(("local".into(), "local".into()))
        }
        _ => Err("HAMN_RELEASE_PROVENANCE must be workflow or solo-local".into()),
    }
}

/// The HTTPS base of the published artifact URLs: the repository's GitHub
/// Release downloads for `stable_tag`, which no configured base may
/// override, or else the configured base.
fn base_url(stable_tag: &str, lookup: Lookup) -> Result<String, String> {
    let repository = lookup("HAMN_RELEASE_REPOSITORY")?;
    let configured = lookup("HAMN_RELEASE_BASE_URL")?;
    let url = if repository.is_empty() {
        if configured.is_empty() {
            return Err("HAMN_RELEASE_BASE_URL is required outside GitHub Actions".into());
        }
        configured
    } else {
        if !is_repository(&repository) {
            return Err("HAMN_RELEASE_REPOSITORY is invalid".into());
        }
        if !configured.is_empty() {
            return Err("HAMN_RELEASE_BASE_URL must not override the canonical GitHub Release base".into());
        }
        format!("https://github.com/{repository}/releases/download/{stable_tag}")
    };
    if !url.starts_with("https://") {
        return Err("release base URL must use HTTPS".into());
    }
    Ok(url)
}

/// The reviewed budget, or the test budget where it is allowed.
fn size_budget(root: &Path, lookup: Lookup) -> Result<PathBuf, String> {
    let test_budget = lookup("HAMN_TEST_RELEASE_SIZE_BUDGET")?;
    if test_budget.is_empty() {
        return Ok(root.join("guest/image/release-size-budget.json"));
    }
    if lookup("HAMN_RELEASE_ALLOW_LOCAL")? != "1" || !lookup("GITHUB_ACTIONS")?.is_empty() {
        return Err("test size budget is forbidden in release workflows".into());
    }
    Ok(PathBuf::from(test_budget))
}

fn promote(args: &[String], lookup: Lookup) -> Result<(), String> {
    let request = request(args, lookup)?;
    let input_dir = existing_directory(request.input_dir, "INPUT_DIR is unsafe")?;
    let output_dir = existing_directory(request.output_dir, "OUTPUT_DIR is unsafe")?;
    let mut entries = fs::read_dir(output_dir).map_err(|error| format!("{}: {error}", output_dir.display()))?;
    if entries.next().is_some() {
        return Err("OUTPUT_DIR must be empty".into());
    }
    let candidate_dir = input_dir.join("hamn-candidate");
    let evidence_dir = input_dir.join("hamn-evidence");
    let is_directory = |path: &Path| fs::symlink_metadata(path).is_ok_and(|info| info.file_type().is_dir());
    if !is_directory(&candidate_dir) || !is_directory(&evidence_dir) {
        return Err("candidate or hosted evidence directory is missing".into());
    }
    let stable_tag = request.stable_tag;
    let host = format!("hamn-{stable_tag}-darwin-arm64.tar.gz");
    let guest = format!("hamn-{stable_tag}-ubuntu-24.04-arm64.img");
    let sbom = format!("hamn-{stable_tag}.spdx.json");
    let installer = "install.sh";
    let candidate = candidate_dir.join("candidate.json");
    let checksums = candidate_dir.join("SHA256SUMS");
    let evidence = evidence_dir.join("hosted-validation-evidence.json");
    let inputs = [
        candidate.clone(),
        checksums.clone(),
        candidate_dir.join(&host),
        candidate_dir.join(&guest),
        candidate_dir.join(&sbom),
        candidate_dir.join(installer),
        evidence.clone(),
    ];
    for path in &inputs {
        owned_regular(path).map_err(|_| format!("unsafe release input: {}", path.display()))?;
    }
    if !checksums_match(&candidate_dir) {
        return Err("candidate artifact hashes do not match".into());
    }

    let checkout = Checkout::current()?;
    let commit = checkout.commit(request.reference).map_err(|_| "RELEASE_REF is not a commit")?;
    let tree = checkout.tree(&commit).map_err(|_| "cannot resolve release source tree")?;
    let promotion = Promotion {
        stable_tag,
        candidate_tag: request.candidate_tag,
        commit: &commit,
        tree: &tree,
        run: &request.run,
        attempt: &request.attempt,
        artifacts: [&host, &guest, &sbom, installer],
    };
    verify_hosted(&candidate_dir, &evidence, &promotion)?;
    let budget = size_budget(&checkout.root, lookup)?;
    let report = evidence_dir.join("guest-image-size-report.json");
    verify_size(&checkout.root, &candidate_dir.join(&guest), &report, &budget, &commit).map_err(|error| {
        format!("guest image size evidence or reviewed release budget is missing or invalid: {error}")
    })?;

    // Only the schema v3 manifest is published; clients up to v0.1.2 read
    // the removed v2 manifest and must reinstall with install.sh.
    let manifest = output_dir.join("hamn-update-manifest-v3.json");
    write_manifest(&manifest, stable_tag, &commit, &request.base_url, &candidate_dir, &host, &guest)?;
    let accepted = evidence_dir.join(ACCEPTED_MANIFEST);
    accept_manifest(Acceptance::of_this_host(), &candidate_dir.join(&host), &manifest, &accepted)?;
    set_mode(&manifest, 0o644)?;
    copy_new(&candidate, &output_dir.join("candidate.json"), 0o644)?;
    copy_new(&checksums, &output_dir.join("SHA256SUMS"), 0o644)?;
    copy_new(&evidence, &output_dir.join("hosted-validation-evidence.json"), 0o644)?;
    let promoted = output_dir.join("promoted-from-rc");
    write_new(&promoted, format!("{}\n", request.candidate_tag).as_bytes())?;
    set_mode(&promoted, 0o644)?;
    println!("verified hosted candidate {}; publish exact bytes without rebuilding", request.candidate_tag);
    Ok(())
}

/// The arguments and environment of `validate-manifest`, checked before any
/// candidate file is read.
#[derive(Debug, PartialEq, Eq)]
struct Validation<'a> {
    stable_tag: &'a str,
    reference: &'a str,
    candidate_dir: &'a Path,
    output: &'a Path,
    base_url: String,
}

fn validation<'a>(args: &'a [String], lookup: Lookup) -> Result<Validation<'a>, String> {
    let [stable_tag, reference, candidate_dir, output] = args else {
        return Err(VALIDATE_USAGE.into());
    };
    if args.iter().any(String::is_empty) {
        return Err(VALIDATE_USAGE.into());
    }
    if !is_release_tag(stable_tag) {
        return Err("stable tag is invalid".into());
    }
    let base_url = base_url(stable_tag, lookup)?;
    let candidate_dir = existing_directory(candidate_dir, "CANDIDATE_DIR is unsafe")?;
    let output = Path::new(output);
    if is_present(output) {
        return Err("OUTPUT_FILE already exists".into());
    }
    Ok(Validation { stable_tag, reference, candidate_dir, output, base_url })
}

/// `validate-manifest`: see the module documentation.
fn record_acceptance(args: &[String], lookup: Lookup) -> Result<(), String> {
    let Validation { stable_tag, reference, candidate_dir, output, base_url } = validation(args, lookup)?;
    let host = format!("hamn-{stable_tag}-darwin-arm64.tar.gz");
    let guest = format!("hamn-{stable_tag}-ubuntu-24.04-arm64.img");
    let candidate = candidate_dir.join("candidate.json");
    let inputs =
        [candidate.clone(), candidate_dir.join("SHA256SUMS"), candidate_dir.join(&host), candidate_dir.join(&guest)];
    for path in &inputs {
        owned_regular(path).map_err(|_| format!("unsafe candidate input: {}", path.display()))?;
    }
    if !checksums_match(candidate_dir) {
        return Err("candidate artifact hashes do not match".into());
    }
    let checkout = Checkout::current()?;
    let commit = checkout.commit(reference).map_err(|_| "COMMIT is not a commit")?;
    if commit != checkout.head()? {
        return Err("COMMIT does not match the checked-out commit".into());
    }
    let tree = checkout.tree(&commit).map_err(|_| "cannot resolve release source tree")?;
    let identity = read_json(&candidate)?;
    if identity["version"] != stable_tag
        || !identity["tag"].as_str().is_some_and(|tag| is_candidate_of(tag, stable_tag))
        || identity["commit"] != commit.as_str()
        || identity["sourceTree"] != tree.as_str()
    {
        return Err("candidate.json does not name the stable tag, COMMIT and its source tree".into());
    }

    let workspace = Workspace::create(&std::env::temp_dir(), "hamn-manifest-acceptance.")
        .map_err(|error| format!("cannot create manifest acceptance workspace: {error}"))?;
    let manifest = workspace.path().join("hamn-update-manifest-v3.json");
    write_manifest(&manifest, stable_tag, &commit, &base_url, candidate_dir, &host, &guest)?;
    validate_manifest(&candidate_dir.join(&host), &manifest)?;
    let accepted = fs::read(&manifest).map_err(|error| format!("{}: {error}", manifest.display()))?;
    workspace.remove()?;
    write_whole_new(output, &accepted)?;
    println!("the candidate client accepts the {stable_tag} update manifest; recorded it in {}", output.display());
    Ok(())
}

/// Writes `data` to the new file `path` with mode 0644. An existing path is
/// never replaced, and a file this call created is removed again when
/// writing it fails, so `path` holds all of `data` or nothing of ours.
fn write_whole_new(path: &Path, data: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(path)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    let written = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("{}: {error}", path.display()))
        .and_then(|()| set_mode(path, 0o644));
    if written.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    written
}

/// Builds the guest image tool with `make -C ROOT/guest image-tool`, then
/// runs `guest/build/hamn-image-tool verify-release-size IMAGE REPORT BUDGET
/// COMMIT`, which accepts only non-review-only evidence of exactly these
/// image bytes, from COMMIT, within the budget. Both keep their diagnostics
/// on standard error; make's standard output is discarded.
fn verify_size(root: &Path, image: &Path, report: &Path, budget: &Path, commit: &str) -> Result<(), String> {
    let environment = environment(&[])?;
    let spec = Spec { environment: Some(&environment), ..Spec::default() };
    let guest = root.join("guest");
    let build: [&OsStr; 5] =
        ["-s".as_ref(), "--no-print-directory".as_ref(), "-C".as_ref(), guest.as_os_str(), "image-tool".as_ref()];
    process::run_passing_stderr(OsStr::new("make"), &build, &spec, MAKE_TIMEOUT)?;
    let tool = guest.join("build/hamn-image-tool");
    let verify: [&OsStr; 5] =
        ["verify-release-size".as_ref(), image.as_os_str(), report.as_os_str(), budget.as_os_str(), commit.as_ref()];
    print!("{}", process::run_passing_stderr(tool.as_os_str(), &verify, &spec, SIZE_TIMEOUT)?);
    Ok(())
}

/// How publication shows that the candidate's own client accepts the
/// generated manifest; see "Manifest acceptance" in the module
/// documentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Acceptance {
    /// Run the darwin-arm64 client here; a present [`ACCEPTED_MANIFEST`]
    /// must match too.
    CandidateClient,
    /// The client cannot run here: the candidate job's
    /// [`ACCEPTED_MANIFEST`] is required and must match.
    AcceptedRecord,
}

impl Acceptance {
    /// Only macOS can run the candidate client.
    const fn of_this_host() -> Self {
        if cfg!(target_os = "macos") { Self::CandidateClient } else { Self::AcceptedRecord }
    }
}

/// Shows that the candidate's own client accepts `manifest`, the manifest
/// generated for `host_archive`, as `acceptance` requires. Either way the
/// archive must hold exactly one executable. `accepted` is the candidate
/// job's record ([`ACCEPTED_MANIFEST`]): it counts as present when it names
/// anything at all, a dangling link included, and a present record must be
/// an owned, single-link regular file holding exactly the bytes of
/// `manifest`.
fn accept_manifest(
    acceptance: Acceptance,
    host_archive: &Path,
    manifest: &Path,
    accepted: &Path,
) -> Result<(), String> {
    match acceptance {
        Acceptance::CandidateClient => {
            validate_manifest(host_archive, manifest)?;
            if is_present(accepted) { matches_accepted(manifest, accepted) } else { Ok(()) }
        }
        Acceptance::AcceptedRecord => {
            host_executable(host_archive)?;
            if !is_present(accepted) {
                return Err(format!("the candidate-accepted manifest is missing: {}", accepted.display()));
            }
            matches_accepted(manifest, accepted)
        }
    }
}

/// Whether `path` names anything, a dangling link included. Only a definite
/// absence reads as absent; any other error reads as present, so the
/// caller's checks of a present path refuse it.
fn is_present(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path), Err(error) if error.kind() == io::ErrorKind::NotFound)
}

/// `accepted` is an owned, single-link regular file with exactly the bytes
/// of `manifest`.
fn matches_accepted(manifest: &Path, accepted: &Path) -> Result<(), String> {
    owned_regular(accepted).map_err(|_| format!("unsafe candidate-accepted manifest: {}", accepted.display()))?;
    let read = |path: &Path| fs::read(path).map_err(|error| format!("{}: {error}", path.display()));
    if read(accepted)? != read(manifest)? {
        return Err("the candidate-accepted manifest differs from the generated v3 manifest".into());
    }
    Ok(())
}

/// Validates the manifest with the exact candidate client's parser (schema,
/// HTTPS URLs and compatibility) instead of a second implementation:
/// `hamn __install-support upgrade fields MANIFEST` must succeed. The
/// archive's digest was verified; only its executable is extracted, into a
/// private directory that is always removed (see [`run_client`]). The
/// client is a darwin-arm64 executable, so this succeeds only there.
fn validate_manifest(host_archive: &Path, manifest: &Path) -> Result<(), String> {
    let member = host_executable(host_archive)?;
    let validator = Workspace::create(&std::env::temp_dir(), "hamn-publish-validator.")
        .map_err(|error| format!("cannot create manifest validator workspace: {error}"))?;
    run_client(host_archive, &member, validator.path(), manifest)?;
    validator.remove()
}

/// Puts `member` (`ROOT/bin/hamn`, see [`executable_member`]), the executable
/// of `host_archive`, at `directory/hamn` with mode 0700 and runs `hamn
/// __install-support upgrade fields MANIFEST`, which must succeed.
/// `directory` is an empty private directory that the caller removes.
///
/// tar, not this process, creates and writes the client. A child forked by
/// another thread of this process keeps copies of our descriptors until it
/// execs, and Linux refuses to start a file that any process holds open for
/// writing (ETXTBSY), so a writer of ours could outlive our own close. tar's
/// writer is its own and closed when it exits, before the client starts.
/// tar strips both leading components, so it writes only `directory/hamn`;
/// that must then be a regular, single-link file of ours, never a link that
/// would run something else.
fn run_client(host_archive: &Path, member: &str, directory: &Path, manifest: &Path) -> Result<(), String> {
    let environment = environment(&[])?;
    let spec = Spec { environment: Some(&environment), ..Spec::default() };
    let extract: [&OsStr; 9] = [
        "-xzf".as_ref(),
        host_archive.as_os_str(),
        "-C".as_ref(),
        directory.as_os_str(),
        "--no-same-owner".as_ref(),
        "--strip-components".as_ref(),
        "2".as_ref(),
        "--".as_ref(),
        member.as_ref(),
    ];
    process::run(OsStr::new("tar"), &extract, &spec, TAR_TIMEOUT)
        .map_err(|error| format!("cannot extract the candidate executable: {error}"))?;
    let client = directory.join("hamn");
    owned_regular(&client).map_err(|_| "the candidate executable is not a regular file".to_owned())?;
    set_mode(&client, 0o700)?;
    let fields: [&OsStr; 4] = ["__install-support".as_ref(), "upgrade".as_ref(), "fields".as_ref(), manifest.as_ref()];
    process::run_passing_stderr(client.as_os_str(), &fields, &spec, CLIENT_TIMEOUT)
        .map_err(|error| format!("the candidate client rejects the generated v3 manifest: {error}"))?;
    Ok(())
}

/// The host archive's one executable member, from its `tar -tzf` listing
/// (bsdtar on macOS, GNU tar on Linux); see [`executable_member`].
fn host_executable(host_archive: &Path) -> Result<String, String> {
    let environment = environment(&[])?;
    let spec = Spec { environment: Some(&environment), ..Spec::default() };
    let list: [&OsStr; 2] = ["-tzf".as_ref(), host_archive.as_os_str()];
    let listing = process::run(OsStr::new("tar"), &list, &spec, TAR_TIMEOUT)
        .map_err(|error| format!("cannot list the candidate host archive: {error}"))?;
    executable_member(&listing).map(str::to_owned)
}

/// The one `ROOT/bin/hamn` member, ROOT a plain name, of a `tar -t`
/// listing (one member per `\n`-terminated line).
fn executable_member(listing: &str) -> Result<&str, String> {
    let mut executables =
        listing.split('\n').filter(|member| member.strip_suffix("/bin/hamn").is_some_and(is_artifact_name));
    let member = executables.next().ok_or("candidate host archive has no executable")?;
    if executables.next().is_some() {
        return Err("candidate host archive has duplicate executables".into());
    }
    Ok(member)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::support::tmp::TempDir;
    use std::collections::BTreeMap;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const RC: &str = "v0.0.1-rc.7";

    fn arguments(stable: &str, candidate: &str) -> Vec<String> {
        [stable, candidate, "HEAD", "input", "output"].map(str::to_owned).to_vec()
    }

    /// `request` with the workflow run 41, attempt 2 and repository
    /// example/hamn unless `changes` replaces (or, with "", unsets) them.
    fn checked(args: &[String], changes: &[(&str, &str)]) -> Result<(String, String, String), String> {
        let mut values: BTreeMap<&str, &str> = BTreeMap::from([
            ("HAMN_EXPECTED_WORKFLOW_RUN", "41"),
            ("HAMN_EXPECTED_WORKFLOW_ATTEMPT", "2"),
            ("HAMN_RELEASE_REPOSITORY", "example/hamn"),
        ]);
        values.extend(changes.iter().copied());
        let lookup = |name: &str| Ok(values.get(name).copied().unwrap_or("").to_owned());
        request(args, &lookup).map(|request| (request.run, request.attempt, request.base_url))
    }

    #[test]
    fn arguments_must_be_five_non_empty_values() {
        let valid = arguments("v0.0.1", RC);
        let canonical = "https://github.com/example/hamn/releases/download/v0.0.1".to_owned();
        assert_eq!(checked(&valid, &[]), Ok(("41".into(), "2".into(), canonical)));
        for count in [0, 1, 4] {
            assert_eq!(checked(&valid[..count], &[]).unwrap_err(), USAGE);
        }
        let mut extra = valid.clone();
        extra.push("more".into());
        assert_eq!(checked(&extra, &[]).unwrap_err(), USAGE);
        for index in 0..valid.len() {
            let mut empty = valid.clone();
            empty[index].clear();
            assert_eq!(checked(&empty, &[]).unwrap_err(), USAGE, "argument {index}");
        }
    }

    #[test]
    fn tags_are_a_release_and_one_of_its_candidates() {
        for stable in ["v0.0.1", "v10.20.30", "v01.0.0"] {
            assert!(checked(&arguments(stable, &format!("{stable}-rc.1")), &[]).is_ok(), "{stable}");
        }
        for stable in ["0.0.1", "v0.0", "v0.0.1.1", "v0.0.1-rc.1", "v0.0.a", "V0.0.1", "v0.0.1 ", "v.0.1", "v0..1", "v"]
        {
            assert_eq!(checked(&arguments(stable, RC), &[]).unwrap_err(), "stable tag is invalid", "{stable}");
        }
        for candidate in [
            "v0.0.2-rc.7",
            "v0.0.1-rc.",
            "v0.0.1-rc.7a",
            "v0.0.1",
            "v0.0.1-beta.7",
            "v0x0x1-rc.7",
            "v0.0.1-rc.-7",
            "xv0.0.1-rc.7",
            "v0.0.1-rc.7 ",
        ] {
            let error = checked(&arguments("v0.0.1", candidate), &[]).unwrap_err();
            assert_eq!(error, "RC tag does not correspond to the stable tag", "{candidate}");
        }
        assert!(checked(&arguments("v0.0.1", "v0.0.1-rc.007"), &[]).is_ok());
    }

    #[test]
    fn provenance_is_a_positive_workflow_run_or_solo_local() {
        let args = arguments("v0.0.1", RC);
        for run in ["", "0", "01", "-1", "+1", "1.0", "abc", "local"] {
            let error = checked(&args, &[("HAMN_EXPECTED_WORKFLOW_RUN", run)]).unwrap_err();
            assert_eq!(error, "HAMN_EXPECTED_WORKFLOW_RUN must be a positive decimal run ID", "{run:?}");
            let error = checked(&args, &[("HAMN_EXPECTED_WORKFLOW_ATTEMPT", run)]).unwrap_err();
            assert_eq!(error, "HAMN_EXPECTED_WORKFLOW_ATTEMPT must be a positive decimal attempt", "{run:?}");
        }
        assert_eq!(checked(&args, &[("HAMN_RELEASE_PROVENANCE", "workflow")]).unwrap().0, "41");
        for provenance in ["local", "Workflow", "solo", "solo-local "] {
            let error = checked(&args, &[("HAMN_RELEASE_PROVENANCE", provenance)]).unwrap_err();
            assert_eq!(error, "HAMN_RELEASE_PROVENANCE must be workflow or solo-local", "{provenance:?}");
        }
        let solo = [("HAMN_RELEASE_PROVENANCE", "solo-local")];
        let without_run = [solo[0], ("HAMN_EXPECTED_WORKFLOW_RUN", ""), ("HAMN_EXPECTED_WORKFLOW_ATTEMPT", "")];
        let (run, attempt, _) = checked(&args, &without_run).unwrap();
        assert_eq!((run.as_str(), attempt.as_str()), ("local", "local"));
        for inputs in [&[("HAMN_EXPECTED_WORKFLOW_ATTEMPT", "")][..], &[("HAMN_EXPECTED_WORKFLOW_RUN", "")], &[]] {
            let changes: Vec<(&str, &str)> = solo.iter().chain(inputs).copied().collect();
            let error = checked(&args, &changes).unwrap_err();
            assert_eq!(error, "solo-local provenance must not accept workflow run inputs", "{inputs:?}");
        }
        let inside = [without_run.as_slice(), &[("GITHUB_ACTIONS", "true")]].concat();
        assert_eq!(checked(&args, &inside).unwrap_err(), "solo-local provenance is unavailable inside GitHub Actions");
        // Only GITHUB_ACTIONS=true, as GitHub sets it, marks a hosted run.
        let other = [without_run.as_slice(), &[("GITHUB_ACTIONS", "false")]].concat();
        assert!(checked(&args, &other).is_ok());
    }

    #[test]
    fn artifact_base_is_the_canonical_release_or_a_configured_https_base() {
        let args = arguments("v0.0.1", RC);
        for repository in ["example", "example/hamn/extra", "exa mple/hamn", "/hamn", "example/", "a/b c"] {
            let error = checked(&args, &[("HAMN_RELEASE_REPOSITORY", repository)]).unwrap_err();
            assert_eq!(error, "HAMN_RELEASE_REPOSITORY is invalid", "{repository}");
        }
        let canonical = "https://github.com/example/hamn/releases/download/v0.0.1";
        let error = checked(&args, &[("HAMN_RELEASE_BASE_URL", canonical)]).unwrap_err();
        assert_eq!(error, "HAMN_RELEASE_BASE_URL must not override the canonical GitHub Release base");
        let local = |base: &str| checked(&args, &[("HAMN_RELEASE_REPOSITORY", ""), ("HAMN_RELEASE_BASE_URL", base)]);
        assert_eq!(local("").unwrap_err(), "HAMN_RELEASE_BASE_URL is required outside GitHub Actions");
        for insecure in ["http://example.invalid/r", "file:///tmp/r", "HTTPS://example.invalid/r", "example.invalid/r"]
        {
            assert_eq!(local(insecure).unwrap_err(), "release base URL must use HTTPS", "{insecure}");
        }
        assert_eq!(local("https://example.invalid/r").unwrap().2, "https://example.invalid/r");
    }

    #[test]
    fn a_test_size_budget_needs_an_explicit_local_run() {
        let root = Path::new("/checkout");
        let reviewed = root.join("guest/image/release-size-budget.json");
        let budget = |values: &[(&str, &str)]| {
            let values: BTreeMap<&str, &str> = values.iter().copied().collect();
            size_budget(root, &|name: &str| Ok(values.get(name).copied().unwrap_or("").to_owned()))
        };
        assert_eq!(budget(&[]).unwrap(), reviewed);
        assert_eq!(budget(&[("GITHUB_ACTIONS", "true"), ("HAMN_TEST_RELEASE_SIZE_BUDGET", "")]).unwrap(), reviewed);
        let test = ("HAMN_TEST_RELEASE_SIZE_BUDGET", "/tmp/budget.json");
        assert_eq!(budget(&[test, ("HAMN_RELEASE_ALLOW_LOCAL", "1")]).unwrap(), Path::new("/tmp/budget.json"));
        for refused in [
            &[test][..],
            &[test, ("HAMN_RELEASE_ALLOW_LOCAL", "true")],
            &[test, ("HAMN_RELEASE_ALLOW_LOCAL", "0")],
            &[test, ("HAMN_RELEASE_ALLOW_LOCAL", "1"), ("GITHUB_ACTIONS", "true")],
            &[test, ("HAMN_RELEASE_ALLOW_LOCAL", "1"), ("GITHUB_ACTIONS", "false")],
        ] {
            assert_eq!(
                budget(refused).unwrap_err(),
                "test size budget is forbidden in release workflows",
                "{refused:?}"
            );
        }
    }

    #[test]
    fn the_host_archive_holds_exactly_one_root_executable() {
        let listing = "hamn-v0.0.1/\nhamn-v0.0.1/bin/\nhamn-v0.0.1/bin/hamn\nhamn-v0.0.1/scripts/x.sh\n";
        assert_eq!(executable_member(listing).unwrap(), "hamn-v0.0.1/bin/hamn");
        assert_eq!(executable_member("./bin/hamn").unwrap(), "./bin/hamn");
        for missing in
            ["", "bin/hamn\n", "a/b/bin/hamn\n", "a/bin/hamn2\n", "a/bin/hamn/\n", "a b/bin/hamn\n", "a/bin/hamn\r\n"]
        {
            assert_eq!(
                executable_member(missing).unwrap_err(),
                "candidate host archive has no executable",
                "{missing:?}"
            );
        }
        let duplicate = "a/bin/hamn\nb/bin/hamn\n";
        assert_eq!(executable_member(duplicate).unwrap_err(), "candidate host archive has duplicate executables");
    }

    const ROOT: &str = "hamn-v0.0.1-darwin-arm64";
    const MANIFEST: &[u8] = b"{\"schemaVersion\":3,\"version\":\"v0.0.1\"}\n";

    /// Writes a gzip ustar archive, as macOS tar writes the candidate's: the
    /// directories ROOT/ and ROOT/bin/, then `members`, each a regular file
    /// with mode 0755.
    fn archive(path: &Path, members: &[(&str, &[u8])]) {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        for directory in [format!("{ROOT}/"), format!("{ROOT}/bin/")] {
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::Directory);
            header.set_size(0);
            header.set_mode(0o755);
            builder.append_data(&mut header, &directory, io::empty()).unwrap();
        }
        for (name, data) in members {
            let mut header = tar::Header::new_ustar();
            header.set_entry_type(tar::EntryType::Regular);
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            builder.append_data(&mut header, name, *data).unwrap();
        }
        fs::write(path, builder.into_inner().unwrap().finish().unwrap()).unwrap();
    }

    /// A host archive whose only executable is `client`.
    fn host_archive(path: &Path, client: &[u8]) {
        archive(path, &[(&format!("{ROOT}/bin/hamn"), client), (&format!("{ROOT}/share/hamn/url"), b"x\n")]);
    }

    /// A client script that accepts exactly `__install-support upgrade
    /// fields MANIFEST` and copies MANIFEST to `seen`, so a test sees which
    /// bytes it accepted.
    fn accepting_client(seen: &Path) -> Vec<u8> {
        let fields = r#"[ "$#" = 4 ] && [ "$1 $2 $3" = "__install-support upgrade fields" ]"#;
        format!("#!/bin/sh\n{fields} && cp \"$4\" '{}'\n", seen.display()).into_bytes()
    }

    /// `check` refuses every way `accepted` (holding exactly MANIFEST) can
    /// differ by a byte or be other than an owned, single-link regular file;
    /// afterwards `accepted` holds exactly MANIFEST again and is accepted.
    fn assert_refuses_bad_records(accepted: &Path, check: &dyn Fn() -> Result<(), String>) {
        let unsafe_record = format!("unsafe candidate-accepted manifest: {}", accepted.display());
        let differs = "the candidate-accepted manifest differs from the generated v3 manifest";
        let mut flipped = MANIFEST.to_vec();
        flipped[1] ^= 1;
        let longer = [MANIFEST, b" "].concat();
        let shorter = &MANIFEST[..MANIFEST.len() - 1];
        for bytes in [&flipped[..], &longer[..], shorter, &[]] {
            fs::write(accepted, bytes).unwrap();
            assert_eq!(check().unwrap_err(), differs, "{:?}", String::from_utf8_lossy(bytes));
        }
        fs::write(accepted, MANIFEST).unwrap();
        let parent = accepted.parent().unwrap();
        // A link, even to the exact bytes or to nothing, is refused.
        let exact = parent.join("exact-copy.json");
        fs::write(&exact, MANIFEST).unwrap();
        let moved = parent.join("moved.json");
        fs::rename(accepted, &moved).unwrap();
        for target in [exact.clone(), parent.join("absent.json")] {
            symlink(&target, accepted).unwrap();
            assert_eq!(check().unwrap_err(), unsafe_record, "link to {}", target.display());
            fs::remove_file(accepted).unwrap();
        }
        fs::create_dir(accepted).unwrap();
        assert_eq!(check().unwrap_err(), unsafe_record, "directory");
        fs::remove_dir(accepted).unwrap();
        fs::rename(&moved, accepted).unwrap();
        // A second name lets another path change the record.
        let second = parent.join("second-name.json");
        fs::hard_link(accepted, &second).unwrap();
        assert_eq!(check().unwrap_err(), unsafe_record, "hard link");
        fs::remove_file(&second).unwrap();
        fs::remove_file(&exact).unwrap();
        check().unwrap();
    }

    #[test]
    fn only_macos_runs_the_candidate_client() {
        let expected =
            if std::env::consts::OS == "macos" { Acceptance::CandidateClient } else { Acceptance::AcceptedRecord };
        assert_eq!(Acceptance::of_this_host(), expected);
    }

    #[test]
    fn without_the_client_the_accepted_record_is_required_byte_for_byte() {
        let directory = TempDir::new("hamn-publish-accepted-");
        let root = directory.path();
        let host = root.join("host.tar.gz");
        // This client fails if it runs: acceptance here never runs it.
        host_archive(&host, b"#!/bin/sh\nexit 9\n");
        let manifest = root.join("hamn-update-manifest-v3.json");
        fs::write(&manifest, MANIFEST).unwrap();
        let accepted = root.join(ACCEPTED_MANIFEST);
        let check = || accept_manifest(Acceptance::AcceptedRecord, &host, &manifest, &accepted);
        let missing = format!("the candidate-accepted manifest is missing: {}", accepted.display());
        assert_eq!(check().unwrap_err(), missing);
        fs::write(&accepted, MANIFEST).unwrap();
        check().unwrap();
        assert_refuses_bad_records(&accepted, &check);
        // The archive must still hold exactly one executable.
        let (bin, other) = (format!("{ROOT}/bin/hamn"), format!("{ROOT}/bin/other"));
        archive(&host, &[(&other, b"x")]);
        assert_eq!(check().unwrap_err(), "candidate host archive has no executable");
        archive(&host, &[(&bin, b"x"), ("b/bin/hamn", b"x")]);
        assert_eq!(check().unwrap_err(), "candidate host archive has duplicate executables");
        fs::write(&host, b"not a gzip tar archive\n").unwrap();
        let error = check().unwrap_err();
        assert!(error.starts_with("cannot list the candidate host archive"), "{error}");
        assert_eq!(fs::read(&manifest).unwrap(), MANIFEST, "acceptance changed the manifest");
    }

    #[test]
    fn the_candidate_client_runs_and_a_present_record_must_match_too() {
        let directory = TempDir::new("hamn-publish-client-");
        let root = directory.path();
        let host = root.join("host.tar.gz");
        let seen = root.join("seen.json");
        host_archive(&host, &accepting_client(&seen));
        let manifest = root.join("hamn-update-manifest-v3.json");
        fs::write(&manifest, MANIFEST).unwrap();
        let accepted = root.join(ACCEPTED_MANIFEST);
        let check = || accept_manifest(Acceptance::CandidateClient, &host, &manifest, &accepted);
        // Without a record, the client alone decides.
        check().unwrap();
        assert_eq!(fs::read(&seen).unwrap(), MANIFEST, "the client did not see the generated manifest");
        fs::write(&accepted, MANIFEST).unwrap();
        check().unwrap();
        assert_refuses_bad_records(&accepted, &check);
        // A matching record never stands in for a client that rejects.
        let rejected = "the candidate client rejects the generated v3 manifest";
        host_archive(&host, b"#!/bin/sh\nexit 3\n");
        assert!(check().unwrap_err().starts_with(rejected));
        fs::remove_file(&accepted).unwrap();
        assert!(check().unwrap_err().starts_with(rejected));
        // No client runs from an archive without exactly one executable.
        fs::remove_file(&seen).unwrap();
        archive(&host, &[(&format!("{ROOT}/bin/hamn"), &accepting_client(&seen)), ("b/bin/hamn", b"x")]);
        assert_eq!(check().unwrap_err(), "candidate host archive has duplicate executables");
        assert!(!seen.exists(), "a client ran from an archive with two executables");
    }

    /// Another test thread's spawn forks a child that holds copies of all of
    /// this process's descriptors until it execs. If the client's writable
    /// descriptor is among them, Linux refuses to start the client with
    /// ETXTBSY ("Text file busy") even after this process closed its own. Here
    /// such a child is forked exactly when the client file is created and is
    /// kept until the client has run, so the outcome does not depend on timing.
    /// When this process wrote the client (`tar -xzO` into a file of ours),
    /// the child forked inside our `open` kept that writer and the client
    /// never started; now tar creates the file, the child is forked while
    /// tar runs, and no writer of the client is ever ours to copy.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_child_forked_as_the_client_is_created_cannot_make_it_busy() {
        let directory = TempDir::new("hamn-publish-fork-");
        let root = directory.path();
        let host = root.join("host.tar.gz");
        let seen = root.join("seen.json");
        host_archive(&host, &accepting_client(&seen));
        let manifest = root.join("hamn-update-manifest-v3.json");
        fs::write(&manifest, MANIFEST).unwrap();
        let client_directory = root.join("validator");
        fs::create_dir(&client_directory).unwrap();
        let holder = fork_on_create::Holder::watch(&client_directory);
        let ran = run_client(&host, &format!("{ROOT}/bin/hamn"), &client_directory, &manifest);
        let forked = holder.release();
        assert!(forked, "no child was forked when the client was created");
        ran.unwrap();
        assert_eq!(fs::read(&seen).unwrap(), MANIFEST, "the client did not see the manifest");
    }

    /// An archive whose executable member is a link of `kind` to `target`.
    fn linked_archive(path: &Path, kind: tar::EntryType, target: &Path) {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        let mut builder = tar::Builder::new(encoder);
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(kind);
        header.set_size(0);
        header.set_mode(0o755);
        builder.append_link(&mut header, format!("{ROOT}/bin/hamn"), target).unwrap();
        fs::write(path, builder.into_inner().unwrap().finish().unwrap()).unwrap();
    }

    #[test]
    fn a_client_member_that_is_a_link_never_runs() {
        let directory = TempDir::new("hamn-publish-linked-");
        let root = directory.path();
        let seen = root.join("seen.json");
        // An accepting client outside the extraction directory, which a
        // followed link would run.
        let outside = root.join("outside-client");
        fs::write(&outside, accepting_client(&seen)).unwrap();
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755)).unwrap();
        let manifest = root.join("hamn-update-manifest-v3.json");
        fs::write(&manifest, MANIFEST).unwrap();
        let host = root.join("host.tar.gz");
        let member = format!("{ROOT}/bin/hamn");
        for (index, kind) in [tar::EntryType::Symlink, tar::EntryType::Link].into_iter().enumerate() {
            linked_archive(&host, kind, &outside);
            // The listing still names exactly one executable.
            assert_eq!(host_executable(&host).unwrap(), member, "{kind:?}");
            let client_directory = root.join(format!("validator-{index}"));
            fs::create_dir(&client_directory).unwrap();
            let error = run_client(&host, &member, &client_directory, &manifest).unwrap_err();
            // tar makes the symbolic link, which is refused; it cannot make
            // the hard link, whose target it never extracts or strips away.
            let refused = match kind {
                tar::EntryType::Symlink => error == "the candidate executable is not a regular file",
                _ => error.starts_with("cannot extract the candidate executable")
                    || error == "the candidate executable is not a regular file",
            };
            assert!(refused, "{kind:?}: {error}");
            assert!(!seen.exists(), "{kind:?}: a linked client ran");
            assert_eq!(fs::read(&outside).unwrap(), accepting_client(&seen), "{kind:?}: the link target changed");
        }
    }

    #[test]
    fn a_parent_root_member_is_never_extracted_outside_the_directory() {
        let directory = TempDir::new("hamn-publish-parent-");
        let root = directory.path();
        let seen = root.join("seen.json");
        let manifest = root.join("hamn-update-manifest-v3.json");
        fs::write(&manifest, MANIFEST).unwrap();
        // `..` is an artifact name, so a listing may name `../bin/hamn`;
        // the tar crate refuses to write such a path, so set it directly.
        let member = "../bin/hamn";
        let client = accepting_client(&seen);
        let mut header = tar::Header::new_ustar();
        header.as_ustar_mut().unwrap().name[..member.len()].copy_from_slice(member.as_bytes());
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(client.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()));
        builder.append(&header, client.as_slice()).unwrap();
        let host = root.join("host.tar.gz");
        fs::write(&host, builder.into_inner().unwrap().finish().unwrap()).unwrap();
        let client_directory = root.join("validator");
        fs::create_dir(&client_directory).unwrap();
        // tar strips both leading components or refuses the member; either
        // way nothing is written beside the directory, and a client runs
        // only from directory/hamn.
        match run_client(&host, member, &client_directory, &manifest) {
            Ok(()) => assert_eq!(fs::read(&seen).unwrap(), MANIFEST),
            Err(error) => {
                assert!(error.starts_with("cannot extract the candidate executable"), "{error}");
                assert!(!seen.exists(), "a client ran although extraction failed");
            }
        }
        assert!(!root.join("bin").exists(), "tar wrote outside the directory");
        let entries: Vec<_> = fs::read_dir(&client_directory).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert!(entries.iter().all(|name| name == "hamn"), "{entries:?}");
    }

    /// Forks one child, the holder, on the watching thread as soon as an
    /// entry is created in a watched directory. The kernel raises dnotify's
    /// signal inside the creating `open` (or, when another process creates
    /// the entry, while this thread waits for it) and delivers it to the
    /// watching thread before that thread returns to its caller, so the
    /// holder copies exactly the descriptors open at that moment.
    #[cfg(target_os = "linux")]
    mod fork_on_create {
        use std::ffi::{CString, c_int, c_long, c_void};
        use std::os::unix::ffi::OsStrExt;
        use std::path::Path;
        use std::sync::atomic::{AtomicI32, Ordering};

        // The libc crate does not export these for glibc. Values from
        // include/uapi/asm-generic/fcntl.h (F_SETSIG, F_SETOWN_EX,
        // F_OWNER_TID, struct f_owner_ex) and include/uapi/linux/fcntl.h
        // (DN_CREATE), which x86_64 and aarch64 use.
        const F_SETSIG: c_int = 10;
        const F_SETOWN_EX: c_int = 15;
        const F_OWNER_TID: c_int = 0;
        const DN_CREATE: c_int = 0x4;

        #[repr(C)]
        struct FOwnerEx {
            kind: c_int,
            pid: libc::pid_t,
        }

        /// The holder's process ID once it is forked.
        static HOLDER: AtomicI32 = AtomicI32::new(0);
        /// The release pipe: the holder exits when it reads end of file.
        static RELEASE_READ: AtomicI32 = AtomicI32::new(-1);
        static RELEASE_WRITE: AtomicI32 = AtomicI32::new(-1);

        /// The signal handler: only async-signal-safe calls. A raw clone,
        /// unlike glibc's fork, runs no atfork handlers and takes no locks.
        extern "C" fn fork_holder(_: c_int) {
            if HOLDER.load(Ordering::SeqCst) != 0 {
                return;
            }
            let none: c_long = 0;
            // SAFETY: SIGCHLD alone makes clone a plain fork; the child only
            // closes, reads and exits.
            let pid = unsafe { libc::syscall(libc::SYS_clone, libc::SIGCHLD as c_long, none, none, none, none) };
            if pid == 0 {
                let mut byte = 0u8;
                // SAFETY: descriptors and a byte buffer of this stack frame.
                unsafe {
                    libc::close(RELEASE_WRITE.load(Ordering::SeqCst));
                    libc::read(RELEASE_READ.load(Ordering::SeqCst), (&raw mut byte).cast::<c_void>(), 1);
                    libc::_exit(0);
                }
            }
            HOLDER.store(pid as i32, Ordering::SeqCst);
        }

        /// One armed watch, disarmed with its holder ended and reaped by
        /// [`Holder::release`] or, on a panic, when dropped.
        pub struct Holder {
            directory: c_int,
            previous: libc::sigaction,
            forked: Option<bool>,
        }

        impl Holder {
            /// Watches `directory` for the first entry created in it, on
            /// the calling thread. Only one watch exists at a time.
            pub fn watch(directory: &Path) -> Self {
                assert_eq!(HOLDER.load(Ordering::SeqCst), 0, "a holder is already armed");
                let path = CString::new(directory.as_os_str().as_bytes()).unwrap();
                let signal = libc::SIGRTMIN();
                // SAFETY: plain system calls on owned descriptors and on
                // structures that live through each call.
                unsafe {
                    let mut pipe = [-1; 2];
                    assert_eq!(libc::pipe2(pipe.as_mut_ptr(), libc::O_CLOEXEC), 0, "pipe2");
                    RELEASE_READ.store(pipe[0], Ordering::SeqCst);
                    RELEASE_WRITE.store(pipe[1], Ordering::SeqCst);
                    let mut action: libc::sigaction = std::mem::zeroed();
                    action.sa_sigaction = fork_holder as extern "C" fn(c_int) as libc::sighandler_t;
                    action.sa_flags = libc::SA_RESTART;
                    libc::sigemptyset(&raw mut action.sa_mask);
                    let mut previous: libc::sigaction = std::mem::zeroed();
                    assert_eq!(libc::sigaction(signal, &raw const action, &raw mut previous), 0, "sigaction");
                    let directory = libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC);
                    assert!(directory >= 0, "open {}", std::io::Error::last_os_error());
                    assert_eq!(libc::fcntl(directory, F_SETSIG, signal), 0, "F_SETSIG");
                    // F_NOTIFY makes the whole process the owner; the owner
                    // set afterwards directs the signal to this thread alone.
                    assert_eq!(libc::fcntl(directory, libc::F_NOTIFY, DN_CREATE), 0, "F_NOTIFY");
                    let owner = FOwnerEx { kind: F_OWNER_TID, pid: libc::gettid() };
                    assert_eq!(libc::fcntl(directory, F_SETOWN_EX, &raw const owner), 0, "F_SETOWN_EX");
                    Self { directory, previous, forked: None }
                }
            }

            /// Disarms the watch, ends and reaps the holder, and says
            /// whether one was forked.
            pub fn release(mut self) -> bool {
                self.disarm()
            }

            fn disarm(&mut self) -> bool {
                if let Some(forked) = self.forked {
                    return forked;
                }
                // SAFETY: closes the descriptors `watch` opened, restores the
                // handler it replaced and reaps the child it forked.
                let holder = unsafe {
                    libc::close(self.directory);
                    libc::sigaction(libc::SIGRTMIN(), &raw const self.previous, std::ptr::null_mut());
                    libc::close(RELEASE_WRITE.swap(-1, Ordering::SeqCst));
                    let holder = HOLDER.swap(0, Ordering::SeqCst);
                    if holder > 0 {
                        let mut status = 0;
                        libc::waitpid(holder, &raw mut status, 0);
                    }
                    libc::close(RELEASE_READ.swap(-1, Ordering::SeqCst));
                    holder
                };
                self.forked = Some(holder > 0);
                holder > 0
            }
        }

        impl Drop for Holder {
            fn drop(&mut self) {
                self.disarm();
            }
        }
    }

    /// `validation` with repository example/hamn unless `changes` replaces
    /// (or, with "", unsets) it; the artifact base it chose.
    fn validated(args: &[String], changes: &[(&str, &str)]) -> Result<String, String> {
        let mut values: BTreeMap<&str, &str> = BTreeMap::from([("HAMN_RELEASE_REPOSITORY", "example/hamn")]);
        values.extend(changes.iter().copied());
        let lookup = |name: &str| Ok(values.get(name).copied().unwrap_or("").to_owned());
        validation(args, &lookup).map(|validation| validation.base_url)
    }

    #[test]
    fn manifest_validation_checks_arguments_base_and_paths_before_reading_files() {
        let directory = TempDir::new("hamn-publish-validation-");
        let root = directory.path();
        let text = |path: &Path| path.to_str().unwrap().to_owned();
        let candidate = root.join("candidate");
        fs::create_dir(&candidate).unwrap();
        let output = root.join(ACCEPTED_MANIFEST);
        let arguments = |stable: &str, candidate: &Path, output: &Path| -> Vec<String> {
            vec![stable.into(), "HEAD".into(), text(candidate), text(output)]
        };
        let valid = arguments("v0.0.1", &candidate, &output);
        let canonical = "https://github.com/example/hamn/releases/download/v0.0.1";
        assert_eq!(validated(&valid, &[]).unwrap(), canonical);
        for count in [0, 1, 3] {
            assert_eq!(validated(&valid[..count], &[]).unwrap_err(), VALIDATE_USAGE);
        }
        assert_eq!(validated(&[valid.clone(), vec!["more".into()]].concat(), &[]).unwrap_err(), VALIDATE_USAGE);
        for index in 0..valid.len() {
            let mut empty = valid.clone();
            empty[index].clear();
            assert_eq!(validated(&empty, &[]).unwrap_err(), VALIDATE_USAGE, "argument {index}");
        }
        for stable in ["0.0.1", "v0.0", "v0.0.1-rc.1", "V0.0.1", "v0.0.1 "] {
            let error = validated(&arguments(stable, &candidate, &output), &[]).unwrap_err();
            assert_eq!(error, "stable tag is invalid", "{stable}");
        }
        // The same artifact base as publish: canonical, never overridden.
        let error = validated(&valid, &[("HAMN_RELEASE_BASE_URL", canonical)]).unwrap_err();
        assert_eq!(error, "HAMN_RELEASE_BASE_URL must not override the canonical GitHub Release base");
        let invalid = [("HAMN_RELEASE_REPOSITORY", "example/hamn/extra")];
        assert_eq!(validated(&valid, &invalid).unwrap_err(), "HAMN_RELEASE_REPOSITORY is invalid");
        let local = |base: &str| validated(&valid, &[("HAMN_RELEASE_REPOSITORY", ""), ("HAMN_RELEASE_BASE_URL", base)]);
        assert_eq!(local("").unwrap_err(), "HAMN_RELEASE_BASE_URL is required outside GitHub Actions");
        assert_eq!(local("http://example.invalid/r").unwrap_err(), "release base URL must use HTTPS");
        assert_eq!(local("https://example.invalid/r").unwrap(), "https://example.invalid/r");
        // CANDIDATE_DIR is a directory, not a link.
        let link = root.join("candidate-link");
        symlink(&candidate, &link).unwrap();
        let file = root.join("file");
        fs::write(&file, "x").unwrap();
        for unsafe_directory in [root.join("missing"), link, file] {
            let error = validated(&arguments("v0.0.1", &unsafe_directory, &output), &[]).unwrap_err();
            assert_eq!(error, "CANDIDATE_DIR is unsafe", "{}", unsafe_directory.display());
        }
        // OUTPUT_FILE is never replaced: a file, a directory or a link, even
        // a dangling one, is refused and left as it was.
        fs::write(&output, "kept").unwrap();
        assert_eq!(validated(&valid, &[]).unwrap_err(), "OUTPUT_FILE already exists");
        assert_eq!(fs::read_to_string(&output).unwrap(), "kept");
        let dangling = root.join("dangling.json");
        symlink(root.join("absent.json"), &dangling).unwrap();
        for existing in [dangling, candidate.clone()] {
            let error = validated(&arguments("v0.0.1", &candidate, &existing), &[]).unwrap_err();
            assert_eq!(error, "OUTPUT_FILE already exists", "{}", existing.display());
        }
        assert!(!root.join("absent.json").exists());
    }

    #[test]
    fn whole_new_files_get_exact_modes_and_never_replace_a_path() {
        let directory = TempDir::new("hamn-publish-write-");
        let path = directory.path().join("record.json");
        write_whole_new(&path, MANIFEST).unwrap();
        assert_eq!(fs::read(&path).unwrap(), MANIFEST);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o7777, 0o644);
        assert!(write_whole_new(&path, b"replaced").unwrap_err().contains("exists"));
        assert_eq!(fs::read(&path).unwrap(), MANIFEST);
        let missing = directory.path().join("missing/record.json");
        assert!(write_whole_new(&missing, MANIFEST).is_err());
        assert!(!missing.exists());
    }
}
