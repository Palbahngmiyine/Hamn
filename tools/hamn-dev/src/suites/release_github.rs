//! Release Please coordination against recorded `gh` and `git` responses:
//! release PRs complete only for their exact, published, immutable version,
//! and new release notes wait until the current version is published.
use crate::release::github::{Commands, complete, ready, report_pr};
use crate::release::process::Output;
use crate::runner::{self, case};
use serde_json::{Value, json};
use std::cell::RefCell;
use std::os::unix::process::ExitStatusExt;
use std::process::{ExitCode, ExitStatus};
use std::time::Duration;

pub fn main(filters: &[String]) -> ExitCode {
    runner::run(
        "release-github",
        "release PR completion and publication readiness",
        vec![
            case("published_ancestor_completes_only_pending_label", published_ancestor_completes_only_pending_label),
            case(
                "wrong_version_unrelated_commit_and_already_completed_are_untouched",
                wrong_version_unrelated_commit_and_already_completed_are_untouched,
            ),
            case(
                "unpublished_mutable_wrong_tag_or_wrong_commit_cannot_complete",
                unpublished_mutable_wrong_tag_or_wrong_commit_cannot_complete,
            ),
            case(
                "git_failure_and_invalid_listings_do_not_clear_pending",
                git_failure_and_invalid_listings_do_not_clear_pending,
            ),
            case("invalid_identity_cannot_call_github", invalid_identity_cannot_call_github),
            case(
                "manifest_merge_defers_until_exact_release_is_published",
                manifest_merge_defers_until_exact_release_is_published,
            ),
            case("gh_crlf_headers_and_plain_lf_both_parse", gh_crlf_headers_and_plain_lf_both_parse),
            case(
                "api_and_network_failures_do_not_look_like_pending_publication",
                api_and_network_failures_do_not_look_like_pending_publication,
            ),
            case("invalid_or_wrong_release_is_rejected", invalid_or_wrong_release_is_rejected),
            case("invalid_configuration_cannot_call_the_api", invalid_configuration_cannot_call_the_api),
            case("reporting_the_release_pr_only_reads", reporting_the_release_pr_only_reads),
            case("no_release_pr_reports_nothing_due", no_release_pr_reports_nothing_due),
            case(
                "stranded_release_branch_names_the_actions_setting",
                stranded_release_branch_names_the_actions_setting,
            ),
            case(
                "merged_published_release_branch_at_main_is_not_stranded",
                merged_published_release_branch_at_main_is_not_stranded,
            ),
            case(
                "merged_published_release_branch_behind_main_is_not_stranded",
                merged_published_release_branch_behind_main_is_not_stranded,
            ),
            case("unreleased_release_branch_stays_stranded", unreleased_release_branch_stays_stranded),
            case("unreadable_release_proof_is_an_error", unreadable_release_proof_is_an_error),
            case(
                "release_pr_is_found_by_branch_beside_unrelated_prs",
                release_pr_is_found_by_branch_beside_unrelated_prs,
            ),
            case(
                "ambiguous_or_invalid_release_pr_cannot_be_reported",
                ambiguous_or_invalid_release_pr_cannot_be_reported,
            ),
        ],
        filters,
    )
}

const COMMIT: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const MERGE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn exited(code: i32, stdout: &str, stderr: &str) -> Output {
    Output {
        status: ExitStatus::from_raw(code << 8),
        stdout: stdout.as_bytes().to_vec(),
        stderr: stderr.as_bytes().to_vec(),
    }
}

type Reply = Result<Output, String>;

/// Answers each command through `respond` and records every call.
struct Recorded<F: Fn(&str, &[String]) -> Reply> {
    respond: F,
    calls: RefCell<Vec<(String, Vec<String>, Duration)>>,
}

impl<F: Fn(&str, &[String]) -> Reply> Recorded<F> {
    fn new(respond: F) -> Self {
        Self { respond, calls: RefCell::new(Vec::new()) }
    }

    /// The argument lists of calls that start with `program prefix...`.
    fn calls_to(&self, program: &str, prefix: &[&str]) -> Vec<Vec<String>> {
        self.calls
            .borrow()
            .iter()
            .filter(|(called, args, _)| called == program && args.iter().zip(prefix).all(|(arg, word)| arg == word))
            .map(|(_, args, _)| args.clone())
            .collect()
    }
}

impl<F: Fn(&str, &[String]) -> Reply> Commands for Recorded<F> {
    fn run(&self, program: &str, args: &[String], timeout: Duration) -> Reply {
        self.calls.borrow_mut().push((program.to_owned(), args.to_vec(), timeout));
        (self.respond)(program, args)
    }
}

fn published_release() -> Value {
    json!({"tagName": "v0.1.0", "targetCommitish": COMMIT, "isDraft": false, "isPrerelease": false, "isImmutable": true})
}

struct Completion {
    release: Value,
    version: &'static str,
    ancestor: Option<i32>,
    pending: Value,
}

impl Default for Completion {
    fn default() -> Self {
        Self {
            release: published_release(),
            version: "0.1.0",
            ancestor: Some(0),
            pending: json!([{"number": 43, "mergeCommit": {"oid": MERGE}}]),
        }
    }
}

impl Completion {
    /// Runs completion; returns its result and the `gh pr edit` calls.
    fn exercise(self) -> (Result<Vec<u64>, String>, Vec<Vec<String>>) {
        let commands = Recorded::new(|program: &str, args: &[String]| {
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            match (program, words.as_slice()) {
                ("gh", ["release", "view", ..]) => Ok(exited(0, &self.release.to_string(), "")),
                ("gh", ["pr", "list", ..]) => Ok(exited(0, &self.pending.to_string(), "")),
                ("git", ["merge-base", "--is-ancestor", ..]) => Ok(match self.ancestor {
                    Some(code) => exited(code, "", ""),
                    None => {
                        Output { status: ExitStatus::from_raw(libc::SIGKILL), stdout: Vec::new(), stderr: Vec::new() }
                    }
                }),
                ("git", ["show", object]) => {
                    assert_eq!(*object, format!("{MERGE}:.release-please-manifest.json"));
                    Ok(exited(0, &json!({".": self.version}).to_string(), ""))
                }
                ("gh", ["pr", "edit", ..]) => Ok(exited(0, "", "")),
                _ => panic!("unexpected command {program} {args:?}"),
            }
        });
        let result = complete(&commands, "example/hamn", "v0.1.0", COMMIT);
        (result, commands.calls_to("gh", &["pr", "edit"]))
    }
}

fn published_ancestor_completes_only_pending_label() {
    let (result, edits) = Completion::default().exercise();
    assert_eq!(result.unwrap(), [43]);
    assert_eq!(edits, [["pr", "edit", "43", "--repo", "example/hamn", "--remove-label", "autorelease: pending"]]);
}

fn wrong_version_unrelated_commit_and_already_completed_are_untouched() {
    for completion in [
        Completion { version: "0.2.0", ..Completion::default() },
        Completion { ancestor: Some(1), ..Completion::default() },
        Completion { pending: json!([]), ..Completion::default() },
    ] {
        let (result, edits) = completion.exercise();
        assert_eq!(result.unwrap(), Vec::<u64>::new());
        assert!(edits.is_empty(), "{edits:?}");
    }
}

fn unpublished_mutable_wrong_tag_or_wrong_commit_cannot_complete() {
    for (key, value) in [
        ("isDraft", json!(true)),
        ("isPrerelease", json!(true)),
        ("isImmutable", json!(false)),
        ("isImmutable", Value::Null),
        ("tagName", json!("v0.2.0")),
        ("targetCommitish", json!(MERGE)),
        ("unexpected", json!(true)),
    ] {
        let mut release = published_release();
        release[key] = value.clone();
        let (result, edits) = Completion { release, ..Completion::default() }.exercise();
        assert!(result.unwrap_err().contains("immutable, published"), "{key}={value}");
        assert!(edits.is_empty());
    }
}

fn git_failure_and_invalid_listings_do_not_clear_pending() {
    for completion in [
        Completion { ancestor: Some(128), ..Completion::default() },
        Completion { ancestor: None, ..Completion::default() },
        Completion { pending: json!({"number": 43}), ..Completion::default() },
        Completion {
            pending: Value::Array(vec![json!({"number": 1, "mergeCommit": {"oid": MERGE}}); 1000]),
            ..Completion::default()
        },
        Completion { pending: json!([{"number": 0, "mergeCommit": {"oid": MERGE}}]), ..Completion::default() },
        Completion { pending: json!([{"number": "43", "mergeCommit": {"oid": MERGE}}]), ..Completion::default() },
        Completion { pending: json!([{"number": 43.0, "mergeCommit": {"oid": MERGE}}]), ..Completion::default() },
        Completion { pending: json!([{"number": 43, "mergeCommit": {"oid": "b"}}]), ..Completion::default() },
        Completion { pending: json!([{"number": 43, "mergeCommit": null}]), ..Completion::default() },
    ] {
        let pending = completion.pending.to_string();
        let (result, edits) = completion.exercise();
        assert!(result.is_err(), "{pending}");
        assert!(edits.is_empty(), "{pending}");
    }
}

fn invalid_identity_cannot_call_github() {
    for (repository, tag, commit) in [
        ("example/hamn/../../other", "v0.1.0", COMMIT),
        ("example/hamn", "0.1.0", COMMIT),
        ("example/hamn", "v01.0.0", COMMIT),
        ("example/hamn", "v0.1.0-rc.1", COMMIT),
        ("example/hamn", "v0.1.0", &COMMIT[1..]),
        ("example/hamn", "v0.1.0", "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"),
    ] {
        let commands = Recorded::new(|program: &str, args: &[String]| panic!("called {program} {args:?}"));
        assert_eq!(complete(&commands, repository, tag, commit).unwrap_err(), "invalid release identity");
    }
}

fn api_response(status: u16, code: i32, fields: &[(&str, Value)]) -> Reply {
    let mut release = json!({"tag_name": "v0.1.0", "draft": false, "prerelease": false, "immutable": true});
    for (key, value) in fields {
        release[*key] = value.clone();
    }
    Ok(exited(code, &gh_include(status, &release.to_string()), ""))
}

/// `gh api --include` output as gh 2.x writes it: the status line ends with
/// LF, each header and the blank line after them with CRLF.
fn gh_include(status: u16, body: &str) -> String {
    format!(
        "HTTP/2.0 {status} Status\nContent-Type: application/json; charset=utf-8\r\n\
         X-Github-Api-Version-Selected: 2022-11-28\r\n\r\n{body}"
    )
}

/// Readiness with one recorded API reply; asserts the exact request.
fn readiness(reply: Reply) -> Result<bool, String> {
    let reply = RefCell::new(Some(reply));
    let commands = Recorded::new(|_: &str, _: &[String]| reply.borrow_mut().take().expect("one API call"));
    let result = ready(&commands, "example/hamn", &json!({".": "0.1.0"}));
    let calls = commands.calls.borrow();
    let expected = ["api", "--include", "repos/example/hamn/releases/tags/v0.1.0"].map(String::from).to_vec();
    assert_eq!(*calls, [("gh".to_owned(), expected, Duration::from_secs(30))]);
    result
}

fn manifest_merge_defers_until_exact_release_is_published() {
    assert!(!readiness(api_response(404, 1, &[])).unwrap());
    assert!(!readiness(api_response(200, 0, &[("draft", json!(true)), ("immutable", json!(false))])).unwrap());
    assert!(readiness(api_response(200, 0, &[])).unwrap());
}

/// Real gh output has no LF LF: headers and the separating blank line end
/// with CRLF (Release Please run 36234002500 failed on it). Plain LF, which
/// the Python original also accepted, keeps working.
fn gh_crlf_headers_and_plain_lf_both_parse() {
    let release = json!({"tag_name": "v0.1.0", "draft": false, "prerelease": false, "immutable": true});
    let crlf = gh_include(200, &release.to_string());
    assert!(!crlf.contains("\n\n") && crlf.contains("\r\n\r\n"), "{crlf:?}");
    assert!(readiness(Ok(exited(0, &crlf, ""))).unwrap());
    assert!(!readiness(Ok(exited(1, &gh_include(404, "{\"message\":\"Not Found\"}"), ""))).unwrap());
    let lf = format!("HTTP/2.0 200 OK\nContent-Type: application/json\n\n{release}");
    assert!(readiness(Ok(exited(0, &lf, ""))).unwrap());
    // A header block with no blank line after it is still not a response.
    assert!(readiness(Ok(exited(0, "HTTP/2.0 200 OK\nContent-Type: application/json\r\n", ""))).is_err());
}

fn api_and_network_failures_do_not_look_like_pending_publication() {
    for status in [401, 403, 429, 500, 503] {
        assert!(readiness(api_response(status, 1, &[])).is_err(), "{status}");
    }
    // A 404 needs gh's failure status too; a 404 reported as success is not
    // an understood answer.
    assert!(readiness(api_response(404, 0, &[])).is_err());
    assert!(readiness(Ok(exited(1, "", "connection failed"))).unwrap_err().contains("invalid HTTP response"));
    assert!(readiness(Err("gh timed out after 30s".into())).unwrap_err().contains("timed out"));
}

fn invalid_or_wrong_release_is_rejected() {
    for (key, value) in [
        ("tag_name", json!("v0.0.1")),
        ("draft", Value::Null),
        ("prerelease", json!(true)),
        ("immutable", json!(false)),
        ("immutable", Value::Null),
    ] {
        assert!(readiness(api_response(200, 0, &[(key, value.clone())])).is_err(), "{key}={value}");
    }
    assert!(readiness(api_response(202, 0, &[])).unwrap_err().contains("unexpected status"));
    assert!(readiness(Ok(exited(0, "HTTP/2.0 200 OK\n\n{", ""))).is_err());
    assert!(readiness(Ok(exited(0, "HTTP/2.0 200 OK\n\n[]", ""))).is_err());
}

const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

const BRANCH: &str = "release-please--branches--main--components--hamn";

fn release_pr() -> Value {
    json!({"number": 55, "headRefName": BRANCH, "headRefOid": HEAD})
}

/// The head commit of the release branch left behind with no open PR.
const TIP: &str = "dddddddddddddddddddddddddddddddddddddddd";

/// `git/matching-refs` naming the release branch at `TIP`.
fn release_branch() -> Value {
    json!([{"ref": format!("refs/heads/{BRANCH}"), "object": {"sha": TIP, "type": "commit"}}])
}

/// The PR that merged the release branch at `TIP` into `main` as `MERGE`.
fn merged_release_pr() -> Value {
    json!({"number": 107, "headRefOid": TIP, "mergeCommit": {"oid": MERGE}})
}

/// `v0.1.0` as a stable, immutable, published release.
fn published_release_body() -> Value {
    json!({"tag_name": "v0.1.0", "draft": false, "prerelease": false, "immutable": true})
}

struct Report {
    open: Value,
    /// `commits/HEAD/check-suites`.
    suites: Value,
    /// `git/matching-refs` under the release branch prefix.
    branches: Value,
    /// `compare/main...TIP`: how the release branch's head relates to `main`.
    status: Value,
    /// `pr list --state merged` for the release branch.
    merged: Value,
    /// `compare/main...MERGE`: whether `main` contains the merge commit.
    merge_status: Value,
    /// `.release-please-manifest.json` as it is at `TIP`.
    manifest: String,
    /// `releases/tags/v0.1.0`; `None`, and every other tag, answers 404.
    release: Option<Value>,
    /// A command whose arguments contain this fails as `gh` does on HTTP 502.
    failing: Option<String>,
}

impl Default for Report {
    fn default() -> Self {
        Self {
            open: json!([release_pr()]),
            suites: json!({"check_suites": [{"conclusion": "action_required"}]}),
            branches: json!([]),
            status: json!("ahead"),
            merged: json!([]),
            merge_status: json!("identical"),
            manifest: "{\n  \".\": \"0.1.0\"\n}\n".into(),
            release: Some(published_release_body()),
            failing: None,
        }
    }
}

/// No release PR is open, and the release branch at `TIP` is diverged from
/// `main` after its PR was squash merged as `MERGE` and `v0.1.0` published.
/// `merge_status` says how `main` relates to that merge commit.
fn released(merge_status: &str) -> Report {
    Report {
        open: json!([]),
        branches: release_branch(),
        status: json!("diverged"),
        merged: json!([merged_release_pr()]),
        merge_status: json!(merge_status),
        ..Default::default()
    }
}

/// Asserts that a report ran something and that every command only reads.
/// Approving a held run, starting a run, or writing anything is a
/// maintainer's decision and must never happen here.
fn assert_only_reads(ran: &[Vec<String>]) {
    // Without this the loop below would pass on an empty recording.
    assert!(!ran.is_empty());
    for args in ran {
        let words: Vec<&str> = args.iter().map(String::as_str).collect();
        assert!(
            matches!(
                words.as_slice(),
                ["pr", "list", ..]
                    | ["api", _]
                    | ["api", "--include", _]
                    | ["api", "-H", "Accept: application/vnd.github.raw+json", _]
            ),
            "reporting must only read, but ran {words:?}"
        );
        assert!(!args.iter().any(|arg| arg == "-X" || arg == "--method" || arg.contains("approve")), "{words:?}");
    }
}

impl Report {
    /// Runs the report; returns its result and every command it ran.
    fn exercise(self) -> (Result<Option<String>, String>, Vec<Vec<String>>) {
        let commands = Recorded::new(|program: &str, args: &[String]| {
            if self.failing.as_ref().is_some_and(|failing| args.join(" ").contains(failing.as_str())) {
                return Ok(exited(1, "", "gh: Server Error (HTTP 502)"));
            }
            let words: Vec<&str> = args.iter().map(String::as_str).collect();
            match (program, words.as_slice()) {
                ("gh", ["pr", "list", "--repo", "example/hamn", "--state", "merged", rest @ ..]) => {
                    let fields = "number,headRefOid,mergeCommit";
                    assert_eq!(rest, ["--base", "main", "--head", BRANCH, "--limit", "1000", "--json", fields]);
                    Ok(exited(0, &self.merged.to_string(), ""))
                }
                ("gh", ["pr", "list", ..]) => Ok(exited(0, &self.open.to_string(), "")),
                ("gh", ["api", path]) if path.ends_with(&format!("/compare/main...{MERGE}")) => {
                    assert_eq!(*path, format!("repos/example/hamn/compare/main...{MERGE}"));
                    Ok(exited(0, &json!({"status": self.merge_status}).to_string(), ""))
                }
                ("gh", ["api", "-H", "Accept: application/vnd.github.raw+json", path]) => {
                    assert_eq!(*path, format!("repos/example/hamn/contents/.release-please-manifest.json?ref={TIP}"));
                    Ok(exited(0, &self.manifest, ""))
                }
                ("gh", ["api", "--include", path]) => {
                    assert!(path.starts_with("repos/example/hamn/releases/tags/v"), "{path}");
                    Ok(match &self.release {
                        Some(body) if *path == "repos/example/hamn/releases/tags/v0.1.0" => {
                            exited(0, &gh_include(200, &body.to_string()), "")
                        }
                        _ => exited(1, &gh_include(404, "{\"message\":\"Not Found\"}"), "gh: Not Found (HTTP 404)"),
                    })
                }
                ("gh", ["api", path]) if path.ends_with("/check-suites") => {
                    assert_eq!(*path, format!("repos/example/hamn/commits/{HEAD}/check-suites"));
                    Ok(exited(0, &self.suites.to_string(), ""))
                }
                ("gh", ["api", path]) if path.contains("/matching-refs/") => {
                    assert_eq!(*path, "repos/example/hamn/git/matching-refs/heads/release-please--branches--main");
                    Ok(exited(0, &self.branches.to_string(), ""))
                }
                ("gh", ["api", path]) if path.contains("/compare/") => {
                    assert_eq!(*path, format!("repos/example/hamn/compare/main...{TIP}"));
                    Ok(exited(0, &json!({"status": self.status}).to_string(), ""))
                }
                _ => panic!("unexpected command {program} {args:?}"),
            }
        });
        let result = report_pr(&commands, "example/hamn");
        let ran = commands.calls.borrow().iter().map(|(_, args, _)| args.clone()).collect();
        (result, ran)
    }
}

/// Reporting only reads. Approving a held run, starting a run, or writing
/// anything is a maintainer's decision and must never happen here.
fn reporting_the_release_pr_only_reads() {
    for report in [
        Report::default(),
        Report { suites: json!({"check_suites": [{"conclusion": "success"}]}), ..Default::default() },
    ] {
        let (result, ran) = report.exercise();
        assert_eq!(result, Ok(Some(BRANCH.to_owned())));
        assert_eq!(ran.len(), 2, "{ran:?}");
        assert_only_reads(&ran);
    }
}

/// No release PR and no release branch left behind: nothing was due.
fn no_release_pr_reports_nothing_due() {
    let (result, _) = Report { open: json!([]), ..Default::default() }.exercise();
    assert_eq!(result, Ok(None));
}

/// A release branch with commits `main` lacks, and no PR for it, is the state
/// the repository is left in when Actions may not create pull requests. Say
/// which setting that is instead of reporting that nothing was due.
fn stranded_release_branch_names_the_actions_setting() {
    for status in ["ahead", "diverged"] {
        let report =
            Report { open: json!([]), branches: release_branch(), status: json!(status), ..Default::default() };
        let error = report.exercise().0.unwrap_err();
        assert!(error.contains(BRANCH) && error.contains("create pull requests"), "{status}: {error}");
    }
    // A branch `main` already contains, as a merge commit leaves it, holds
    // nothing left to release.
    for status in ["identical", "behind"] {
        let report =
            Report { open: json!([]), branches: release_branch(), status: json!(status), ..Default::default() };
        assert_eq!(report.exercise().0, Ok(None), "{status}");
    }
}

/// Release Please opens every release PR from the same branch, and a squash
/// merge copies its commit onto `main` under a new hash, so with branch
/// deletion off the merged branch stays diverged from `main` until the next
/// release rewrites it. Right after a release `main` is exactly that merge
/// commit, and the branch is finished, not stranded: the Release Please runs
/// after v0.4.0, v0.4.1 and v0.4.2 (41656409448, 43037079082, 49505641427)
/// each failed by calling it stranded.
fn merged_published_release_branch_at_main_is_not_stranded() {
    let (result, ran) = released("identical").exercise();
    assert_eq!(result, Ok(None));
    assert_only_reads(&ran);
}

/// v0.4.2 was published only after #130 and #131 landed on top of its merge
/// commit, so `main` was past the merge when the branch was checked. A merge
/// `main` still contains is just as finished.
fn merged_published_release_branch_behind_main_is_not_stranded() {
    let (result, ran) = released("behind").exercise();
    assert_eq!(result, Ok(None));
    assert_only_reads(&ran);
}

/// Only that whole proof clears a diverged release branch. A branch rewritten
/// for a newer version after an older merge, a PR closed without merging
/// (`--state merged` leaves it out of the listing), a merge `main` does not
/// contain, or a version not published (missing, draft, or newer than the
/// published one) still leaves commits nobody released.
fn unreleased_release_branch_stays_stranded() {
    // Every other step would call this older PR finished; only its head,
    // which is not the branch's head, says it does not speak for the branch.
    let older = json!([{"number": 105, "headRefOid": COMMIT, "mergeCommit": {"oid": MERGE}}]);
    let draft = json!({"tag_name": "v0.1.0", "draft": true, "prerelease": false, "immutable": false});
    for (case, report) in [
        ("no merged PR", Report { merged: json!([]), ..released("identical") }),
        ("rewritten after an older merge", Report { merged: older, ..released("identical") }),
        ("merge only on the branch side", Report { merge_status: json!("ahead"), ..released("identical") }),
        ("merge diverged from main", Report { merge_status: json!("diverged"), ..released("identical") }),
        ("version not published", Report { release: None, ..released("identical") }),
        ("version still a draft", Report { release: Some(draft), ..released("identical") }),
        ("newer version", Report { manifest: "{\".\": \"0.2.0\"}".into(), ..released("identical") }),
        ("ahead with no merged PR", Report { merged: json!([]), status: json!("ahead"), ..released("identical") }),
    ] {
        let (result, ran) = report.exercise();
        let error = result.unwrap_err();
        assert!(error.contains(BRANCH) && error.contains("create pull requests"), "{case}: {error}");
        assert_only_reads(&ran);
    }
}

/// An unreadable answer at any step of the proof is an error of its own: it
/// neither clears the branch nor blames the Actions setting.
fn unreadable_release_proof_is_an_error() {
    let merged = |pr: Value| Report { merged: json!([pr]), ..released("identical") };
    let release = |key: &str, value: Value| {
        let mut body = published_release_body();
        body[key] = value;
        Report { release: Some(body), ..released("identical") }
    };
    let failing = |part: String| Report { failing: Some(part), ..released("identical") };
    for (case, report) in [
        (
            "branch head missing",
            Report { branches: json!([{"ref": format!("refs/heads/{BRANCH}")}]), ..released("identical") },
        ),
        (
            "branch head short",
            Report {
                branches: json!([{"ref": format!("refs/heads/{BRANCH}"), "object": {"sha": "d"}}]),
                ..released("identical")
            },
        ),
        ("merged listing not a list", Report { merged: json!({}), ..released("identical") }),
        // A listing filled to its limit may hide the matching PR.
        ("merged listing full", Report { merged: json!(vec![merged_release_pr(); 1000]), ..released("identical") }),
        ("merged PR number", merged(json!({"number": 0, "headRefOid": TIP, "mergeCommit": {"oid": MERGE}}))),
        ("merged PR head", merged(json!({"number": 107, "headRefOid": "d", "mergeCommit": {"oid": MERGE}}))),
        ("merge commit missing", merged(json!({"number": 107, "headRefOid": TIP, "mergeCommit": null}))),
        ("merge commit short", merged(json!({"number": 107, "headRefOid": TIP, "mergeCommit": {"oid": "b"}}))),
        ("merge comparison unknown", Report { merge_status: json!("unknown"), ..released("identical") }),
        ("merge comparison missing", Report { merge_status: Value::Null, ..released("identical") }),
        ("manifest not JSON", Report { manifest: "0.1.0".into(), ..released("identical") }),
        ("manifest without a version", Report { manifest: "{}".into(), ..released("identical") }),
        ("manifest version invalid", Report { manifest: "{\".\": \"../x\"}".into(), ..released("identical") }),
        ("release is a prerelease", release("prerelease", json!(true))),
        ("release is mutable", release("immutable", json!(false))),
        ("merged listing fails", failing("--state merged".into())),
        ("merge comparison fails", failing(format!("compare/main...{MERGE}"))),
        ("manifest read fails", failing("contents/".into())),
        ("release lookup fails", failing("releases/tags/".into())),
    ] {
        let (result, ran) = report.exercise();
        let error = result.unwrap_err();
        assert!(!error.contains("create pull requests"), "{case}: {error}");
        assert_only_reads(&ran);
    }
}

/// The release PR is recognized by its head branch, not by a label: a label
/// filter answers through GitHub's search index, which still reports no PR
/// seconds after Release Please opened one. Other open PRs on `main` are not
/// release PRs and must not be reported on or counted as ambiguity.
fn release_pr_is_found_by_branch_beside_unrelated_prs() {
    let open = json!([
        {"number": 56, "headRefName": "claude/some-fix", "headRefOid": COMMIT},
        release_pr(),
        {"number": 54, "headRefName": "codex/other", "headRefOid": MERGE},
    ]);
    let (result, _) = Report { open, ..Default::default() }.exercise();
    assert_eq!(result, Ok(Some(BRANCH.to_owned())));
    // Unrelated PRs alone mean no release is due, not a stranded release.
    let open = json!([{"number": 56, "headRefName": "claude/some-fix", "headRefOid": COMMIT}]);
    let (result, _) = Report { open, ..Default::default() }.exercise();
    assert_eq!(result, Ok(None));
}

/// An ambiguous or unusable listing must fail loudly rather than report on the
/// wrong commit, or read a stranded release PR as nothing being due.
fn ambiguous_or_invalid_release_pr_cannot_be_reported() {
    for open in [
        json!([release_pr(), {"number": 56, "headRefName": format!("{BRANCH}-2"), "headRefOid": COMMIT}]),
        json!([{"number": 55, "headRefName": BRANCH}]),
        json!([{"number": 55, "headRefName": format!("{BRANCH};rm"), "headRefOid": HEAD}]),
        json!([{"number": 55, "headRefName": BRANCH, "headRefOid": "short"}]),
        json!([{"number": 0, "headRefName": BRANCH, "headRefOid": HEAD}]),
        json!({}),
    ] {
        let (result, _) = Report { open: open.clone(), ..Default::default() }.exercise();
        assert!(result.is_err(), "{open}");
    }
    // An unreadable suite listing is not "nothing is waiting".
    for suites in [json!({}), json!({"check_suites": {}})] {
        let (result, _) = Report { suites: suites.clone(), ..Default::default() }.exercise();
        assert!(result.is_err(), "{suites}");
    }
    // A listing filled to its limit may hide the release PR behind the page.
    let full: Vec<Value> =
        (0..100).map(|number| json!({"number": number + 1, "headRefName": "x", "headRefOid": COMMIT})).collect();
    let (result, _) = Report { open: json!(full), ..Default::default() }.exercise();
    assert!(result.unwrap_err().contains("incomplete"));
    // An unreadable branch listing must not be read as "nothing was due".
    for (branches, status) in [
        (json!({}), json!("ahead")),
        (json!([{"ref": "refs/tags/v0.1.0"}]), json!("ahead")),
        (release_branch(), json!("unknown")),
        (release_branch(), Value::Null),
    ] {
        let report = Report { open: json!([]), branches: branches.clone(), status, ..Default::default() };
        assert!(report.exercise().0.is_err(), "{branches}");
    }
    let commands = Recorded::new(|program: &str, args: &[String]| panic!("called {program} {args:?}"));
    assert!(report_pr(&commands, "example/hamn/../../other").is_err());
    assert!(commands.calls.borrow().is_empty());
}

fn invalid_configuration_cannot_call_the_api() {
    let commands = Recorded::new(|program: &str, args: &[String]| panic!("called {program} {args:?}"));
    for manifest in [
        Value::Null,
        json!({}),
        json!({".": null}),
        json!({".": "0.1.0-rc.1"}),
        json!({".": "01.0.0"}),
        json!({".": "0.1.0", "other": "0.1.0"}),
        json!({".": "../tag"}),
        json!(["0.1.0"]),
    ] {
        assert!(ready(&commands, "example/hamn", &manifest).is_err(), "{manifest}");
    }
    assert!(ready(&commands, "example/hamn/../../other", &json!({".": "0.1.0"})).is_err());
    assert!(commands.calls.borrow().is_empty());
}
