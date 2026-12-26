//! Services in the VM panel of the real TUI: their states, why one failed,
//! the keys that work for a VM without Docker, and guest text that cannot
//! reach the terminal. The owner of the VM and launchctl are fakes; no VM
//! runs and no change is confirmed.
use crate::runner::{self, case};
use crate::support::services::{self, CANARIES, Owner, make_service, private_file, record_result};
use crate::support::tui::{Harness, Options};
use serde_json::json;
use std::cell::RefCell;
use std::path::Path;
use std::process::ExitCode;

pub fn main(filters: &[String]) -> ExitCode {
    runner::run(
        "tui-services",
        "the VM panel tells services apart and offers what works for them",
        vec![
            case("the_panel_tells_the_state_and_the_failure_of_services", the_panel_tells_the_state_and_the_failure_of_services),
            case("the_keys_of_a_service_say_what_they_do_to_it", the_keys_of_a_service_say_what_they_do_to_it),
            case("logs_open_at_the_end_without_their_control_characters", logs_open_at_the_end_without_their_control_characters),
            case("a_service_is_no_docker_environment", a_service_is_no_docker_environment),
        ],
        filters,
    )
}

/// `db` runs with two connections, `web` sleeps and connects to it, and
/// `shop` failed. The owner of `db` lives until it is dropped.
fn panel() -> (Harness, Owner) {
    let owner = RefCell::new(None);
    let prepare = |preferences: &Path| {
        let home = preferences.parent().unwrap().parent().unwrap();
        services::install_launchctl(home);
        let db = make_service(home, "db", "");
        make_service(home, "web", "listen: \"127.0.0.1:20001\"\nprotocol: http\nidleSeconds: 600\nconnects:\n  - \"db\"\n");
        private_file(&home.join("registered/web"), "");
        record_result(&make_service(home, "shop", ""), &json!({}));
        *owner.borrow_mut() = Some(Owner::start(&db, "running", json!({"state": "running", "openConnections": 2,
            "lastActivityMs": 1797900000123u64, "readySinceMs": 1797900000001u64,
            "from": [{"name": "web", "open": 2}], "connects": []})));
    };
    let mut options = Options::new("containers");
    options.prepare_preferences = Some(&prepare);
    let mut harness = Harness::with(options);
    harness.until("Containers");
    harness.send(b"v", "127.0.0.1:20001");
    let owner = owner.borrow_mut().take().unwrap();
    (harness, owner)
}

/// Selects the only row whose data has `text`.
fn select(harness: &mut Harness, text: &str, shown: &str) {
    harness.write(format!("/{text}\r").as_bytes());
    harness.until(shown);
}

/// Reads until the screen has none of `text`.
fn until_gone(harness: &mut Harness, text: &str) {
    harness.wait(|harness| !harness.screen.text().contains(text));
}

fn assert_no_secret(harness: &Harness) {
    for canary in CANARIES {
        assert!(!harness.output.windows(canary.len()).any(|window| window == canary.as_bytes()), "{canary}");
    }
}

fn the_panel_tells_the_state_and_the_failure_of_services() {
    let (mut harness, _owner) = panel();
    harness.until_all(&[
        "db  Service  running  services only  nginx:1.27  2 connections",
        "web  Service  asleep  127.0.0.1:20001  nginx:1.27",
        "shop  Service  stopped",
        "last start failed: waited for port 8080, but 3000 is open",
    ]);
    // The detail is made of the row and of its neighbours.
    select(&mut harness, "127.0.0.1:20001", "asleep");
    until_gone(&mut harness, "shop");
    harness.write(b"\r");
    harness.until_all(&["State: asleep", "Address: 127.0.0.1:20001", "Connects to: db (running)", "Sleeps: after 600 s without a connection", "Wake: the Mac has room for it now"]);
    assert_no_secret(&harness);
}

fn the_keys_of_a_service_say_what_they_do_to_it() {
    let (mut harness, _owner) = panel();
    select(&mut harness, "127.0.0.1:20001", "asleep");
    until_gone(&mut harness, "shop");
    let cancel = |harness: &mut Harness| {
        harness.write(b"n");
        until_gone(harness, "y = execute");
    };
    for (key, operation, impact) in [
        (&b"s"[..], "Confirm vm start", "With idleSeconds it"),
        (b"t", "Confirm vm stop", "Its data disk and settings are kept"),
        (b"x", "Confirm vm reset", "every file written outside the data disk is lost"),
        (b"\x04", "Confirm vm delete", "Its data disk and settings are kept, and vm"),
        (b"X", "Confirm vm delete", "root disk and data disk with everything on it"),
    ] {
        harness.write(key);
        harness.until_all(&[operation, "Profile: \"web\"", impact, "y = execute"]);
        assert!(!harness.text().contains("container"), "{}", harness.text());
        cancel(&mut harness);
    }
    // A typed command names the service without a selected row.
    harness.write(b":vm stop --profile db\r");
    harness.until_all(&["Confirm vm stop", "Profile: \"db\"", "Its data disk and settings are kept"]);
    cancel(&mut harness);
    // The hint of c leads here, where the loss has to be told.
    harness.write(b":vm apply --profile db --file db.yaml\r");
    harness.until_all(&["Confirm vm apply", "Profile: \"db\"", "Definition file: \"db.yaml\"", "the root disk is replaced", "y = execute"]);
    cancel(&mut harness);
    harness.write(b":vm apply --profile db --file db.yaml --start\r");
    harness.until_all(&["Confirm vm apply", "Profile: \"db\"", "Starts the service: yes", "previous settings and root disk come back", "y = execute"]);
    cancel(&mut harness);
    harness.send(b"c", "vm apply changes the settings of a service");
}

fn logs_open_at_the_end_without_their_control_characters() {
    let (mut harness, _owner) = panel();
    let text: String = (0..60).map(|line| format!("line {line}\n")).collect();
    private_file(&harness.root.join(".hamn/web/logs/service.log"),
        &format!("{text}\x1b]0;a hostile title\x07\x1b[2Jthe last line\n"));
    select(&mut harness, "127.0.0.1:20001", "asleep");
    until_gone(&mut harness, "shop");
    harness.send(b"l", "the last line");
    // Without Enter: the logs carry the name of the selected row.
    harness.until("Profile web");
    assert!(!harness.text().contains("line 0"), "{}", harness.text());
    assert!(!harness.output.windows(4).any(|window| window == b"\x1b]0;"), "a title of the guest reached the terminal");
    // Esc leaves the panel, as from any detail in it.
    harness.write(b"\x1b");
    until_gone(&mut harness, "the last line");
}

fn a_service_is_no_docker_environment() {
    let (mut harness, _owner) = panel();
    harness.write(b"\x1b");
    harness.until("Containers");
    until_gone(&mut harness, "Service");
    harness.send(b"e", "Container environments");
    harness.wait(|harness| !harness.screen.text().contains("[loading]"));
    assert!(!harness.text().contains("127.0.0.1:20001") && !harness.text().contains("shop"), "{}", harness.text());
}
