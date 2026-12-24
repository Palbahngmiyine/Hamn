use clap::Parser;
use std::io::{IsTerminal, Write};
mod build_text;
mod capabilities;
mod cluster_kinds;
mod command_input;
#[cfg(windows)]
mod conpty;
// The C core's Rust side; only control/platform/macos.rs calls it. The policy
// code of services has its own, service/policy.
#[cfg(target_os = "macos")]
mod core;
mod docker;
mod docker_build;
mod docker_context;
mod environments;
mod exec_auth;
mod guarded_action;
mod headless;
mod install_support;
mod kubeconfig;
mod kubernetes;
mod model;
mod native;
mod native_actions;
mod native_flags;
mod platform;
mod preferences;
mod private_files;
mod process_job;
mod query_process;
mod resource_table;
mod service;
// Around the C core's vm apply, so on macOS alone like it.
#[cfg(target_os = "macos")]
mod service_image;
mod stream;
mod terminal_io;
mod terminal_session;
mod termination;
#[cfg(test)]
mod test_fixture;
mod tui;
mod tui_completion;
mod tui_detail;
mod tui_failure;
mod tui_keys;
mod tui_state;
mod tui_theme;
mod upgrade;

fn main() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("__install-support")) {
        std::process::exit(install_support::run());
    }
    let mode = std::env::args().nth(1).unwrap_or_default();
    if let Some(code) = platform::internal_mode(&mode) {
        std::process::exit(code);
    }
    let args: Vec<_> = std::env::args_os().collect();
    if upgrade::is_command(&args) {
        std::process::exit(upgrade::run_cli(&args));
    }
    if let Some(help) = model::upgrade_help(&std::env::args_os().collect::<Vec<_>>()) {
        print!("{help}");
        return;
    }
    let mut request = match model::Request::try_parse() {
        Ok(request) => request,
        Err(error) => {
            if matches!(
                error.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                print!("{error}");
                return;
            }
            println!(
                "{}",
                model::envelope(
                    &model::Request::default(),
                    "parse",
                    Err(model::Failure::new("invalidRequest", error))
                )
            );
            std::process::exit(2);
        }
    };
    if let Err(error) = request.normalize() {
        println!("{}", model::envelope(&request, "parse", Err(error)));
        std::process::exit(2);
    }
    if !request.headless {
        if !request.words.is_empty() {
            println!(
                "{}",
                model::envelope(
                    &request,
                    "mode",
                    Err(model::Failure::new(
                        "invalidRequest",
                        "operations require hamn --headless <operation>"
                    ))
                )
            );
            std::process::exit(2);
        }
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("async runtime");
            if let Err(error) = runtime.block_on(tui::run(request)) {
                // The terminal, and stderr with it, can be what failed.
                let _ = writeln!(std::io::stderr(), "hamn: {error}");
                std::process::exit(1);
            }
            upgrade::after_tui();
            return;
        }
        let message = if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
            "use --headless and an operation"
        } else {
            "a terminal is required; use hamn --headless <operation>"
        };
        println!(
            "{}",
            model::envelope(
                &request,
                "mode",
                Err(model::Failure::new("terminalRequired", message))
            )
        );
        std::process::exit(2);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("async runtime");
    std::process::exit(runtime.block_on(headless::run(request)));
}
