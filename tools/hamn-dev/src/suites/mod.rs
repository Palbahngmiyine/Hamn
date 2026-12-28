//! Host regression suites, each replacing one former tests/host script.
//! `hamn-dev test SUITE [FILTER...]` runs a suite's cases whose names
//! contain a filter (all cases without filters).
use std::process::ExitCode;

mod bootstrap_acquire;
mod control_signed_bootstrap;
mod core_quality;
mod core_worker;
mod diagnostics;
mod docker_api;
mod docker_context;
mod docker_readiness;
mod exec_auth;
mod generation_cleanup;
// Suites that use Darwin process and kqueue APIs build only on macOS; the
// Linux portable gate needs the source-tree suites alone.
#[cfg(target_os = "macos")]
mod guest_image_live;
mod host_install;
mod hosted_validation;
mod install_system_tools;
mod kubernetes_api;
mod measure_upgrade_download;
mod native_flag_inventory;
mod native_query_lifetime;
mod observer_requests;
#[cfg(target_os = "macos")]
mod port_forwarding;
mod profile_yaml;
mod public_export;
mod qcow2;
mod release_artifacts;
mod release_candidate;
mod release_consumer;
mod release_gate;
mod release_github;
mod release_network;
mod release_physical;
mod release_publish;
mod release_repository_preflight;
mod release_request;
mod release_version;
mod released_migration;
mod remote_cancel_boundaries;
mod repository;
mod rust_sdk;
#[cfg(target_os = "macos")]
mod service_build;
mod service_linux;
#[cfg(target_os = "macos")]
mod service_views;
mod single_binary;
mod ssh_deadline;
mod start_preflight;
mod tui;
#[cfg(target_os = "macos")]
mod tui_backpressure;
mod tui_cluster_target;
mod tui_command_completion;
mod tui_create_plugins;
mod tui_docker_all;
mod tui_docker_config;
mod tui_docker_images;
mod tui_environment_actions;
mod tui_guarded_delete;
mod tui_kubectl_output;
mod tui_native_regressions;
mod tui_navigation;
mod tui_outcomes;
mod tui_picker_restore;
mod tui_quoting;
mod tui_refresh;
mod tui_reload;
mod tui_review_improvements;
#[cfg(target_os = "macos")]
mod tui_services;
mod tui_session_management;
mod tui_ssh_timeout;
mod tui_tls_target;
mod tui_workspaces;
mod udp_proxy;
mod uninstall;
mod update_check;
mod update_transaction;
mod update_ux;
mod upgrade_cli;
mod upgrade_concurrency;
mod upgrade_native;
mod upgrade_properties;
mod upgrade_recovery_ownership;
mod vm_apply;
mod vm_purge;
mod vm_reset;
mod vm_up;
#[cfg(target_os = "macos")]
pub(crate) mod workspace_live;

type Suite = (&'static str, fn(&[String]) -> ExitCode);
type Fixture = fn(&str, &[String]) -> ExitCode;

const SUITES: &[Suite] = &[
    ("repository", repository::main),
    ("qcow2", qcow2::main),
    ("diagnostics", diagnostics::main),
    ("docker-readiness", docker_readiness::main),
    ("observer-requests", observer_requests::main),
    #[cfg(target_os = "macos")]
    ("port-forwarding", port_forwarding::main),
    ("remote-cancel-boundaries", remote_cancel_boundaries::main),
    ("release-github", release_github::main),
    ("release-physical", release_physical::main),
    ("release-publisher-consumer", release_consumer::main),
    ("release-publish", release_publish::main),
    #[cfg(target_os = "macos")]
    ("service-build", service_build::main),
    ("service-linux", service_linux::main),
    #[cfg(target_os = "macos")]
    ("service-views", service_views::main),
    ("single-binary", single_binary::main),
    ("ssh-deadline", ssh_deadline::main),
    ("control-signed-bootstrap", control_signed_bootstrap::main),
    ("core-quality", core_quality::main),
    ("core-worker", core_worker::main),
    ("docker-api", docker_api::main),
    ("docker-context", docker_context::main),
    ("exec-auth", exec_auth::main),
    ("kubernetes-api", kubernetes_api::main),
    ("profile-yaml", profile_yaml::main),
    ("vm-apply", vm_apply::main),
    ("vm-purge", vm_purge::main),
    ("vm-reset", vm_reset::main),
    ("vm-up", vm_up::main),
    ("start-preflight", start_preflight::main),
    ("tui-native-regressions", tui_native_regressions::main),
    ("tui-command-completion", tui_command_completion::main),
    ("udp-proxy", udp_proxy::main),
    ("tui-review-improvements", tui_review_improvements::main),
    #[cfg(target_os = "macos")]
    ("tui-services", tui_services::main),
    ("tui-session-management", tui_session_management::main),
    ("tui-outcomes", tui_outcomes::main),
    ("tui-quoting", tui_quoting::main),
    ("tui-reload", tui_reload::main),
    ("tui-refresh", tui_refresh::main),
    ("native-query-lifetime", native_query_lifetime::main),
    ("tui-environment-actions", tui_environment_actions::main),
    ("tui-picker-restore", tui_picker_restore::main),
    #[cfg(target_os = "macos")]
    ("tui-backpressure", tui_backpressure::main),
    ("native-flag-inventory", native_flag_inventory::main),
    ("rust-sdk", rust_sdk::main),
    ("tui", tui::main),
    ("tui-guarded-delete", tui_guarded_delete::main),
    ("tui-navigation", tui_navigation::main),
    ("tui-ssh-timeout", tui_ssh_timeout::main),
    ("tui-workspaces", tui_workspaces::main),
    ("tui-cluster-target", tui_cluster_target::main),
    ("tui-create-plugins", tui_create_plugins::main),
    ("tui-docker-all", tui_docker_all::main),
    ("tui-docker-config", tui_docker_config::main),
    ("tui-docker-images", tui_docker_images::main),
    ("tui-kubectl-output", tui_kubectl_output::main),
    ("tui-tls-target", tui_tls_target::main),
    ("release-version", release_version::main),
    ("release-request", release_request::main),
    ("release-gate", release_gate::main),
    ("hosted-validation", hosted_validation::main),
    ("release-candidate", release_candidate::main),
    ("release-repository-preflight", release_repository_preflight::main),
    ("public-export", public_export::main),
    ("release-network", release_network::main),
    #[cfg(target_os = "macos")]
    ("workspace-live-checks", workspace_live::checks::main),
    #[cfg(target_os = "macos")]
    ("workspace-live", workspace_live::main),
    #[cfg(target_os = "macos")]
    ("workspace-live-management", workspace_live::management_main),
    #[cfg(target_os = "macos")]
    ("guest-image-live", guest_image_live::main),
    ("bootstrap-acquire", bootstrap_acquire::main),
    ("generation-cleanup", generation_cleanup::main),
    ("host-install", host_install::main),
    ("released-migration", released_migration::main),
    ("install-system-tools", install_system_tools::main),
    ("uninstall", uninstall::main),
    ("upgrade-cli", upgrade_cli::main),
    ("upgrade-concurrency", upgrade_concurrency::main),
    ("upgrade-native", upgrade_native::main),
    ("upgrade-properties", upgrade_properties::main),
    ("upgrade-recovery-ownership", upgrade_recovery_ownership::main),
    ("update-check", update_check::main),
    ("update-ux", update_ux::main),
    ("update-transaction", update_transaction::main),
    ("release-artifacts", release_artifacts::main),
    ("measure-upgrade-download", measure_upgrade_download::main),
];

const FIXTURES: &[(&str, Fixture)] = &[
    ("control-signed-bootstrap", control_signed_bootstrap::updater_fixture),
    ("core-worker-external-cli", core_worker::external_cli_fixture),
    ("core-worker-signal-mask", core_worker::signal_mask_fixture),
    ("docker-context-failing-transport", docker_context::failing_transport),
    ("exec-auth", exec_auth::fixture),
    ("native-regressions", tui_native_regressions::fixture),
    (service_linux::app::FIXTURE, service_linux::app::main),
    (service_linux::dockerfile::FIXTURE, service_linux::dockerfile::buildx),
    ("tui-command-completion-kinds", tui_command_completion::kinds_peer),
    (ssh_deadline::UNRESPONSIVE_SSH, ssh_deadline::unresponsive_ssh),
    (ssh_deadline::SLOW_START_SSH, ssh_deadline::slow_start_ssh),
    ("tui-review-improvements", tui_review_improvements::peer),
    ("tui-review-improvements-compose", tui_review_improvements::compose_peer),
    ("tui-session-management-forward", tui_session_management::forward_peer),
    ("tui-session-management-timeout", tui_session_management::timeout_peer),
    ("tui-quoting-kubectl", tui_quoting::installed_kubectl),
    ("tui-reload", tui_reload::fixture),
    ("tui-refresh", tui_refresh::fixture),
    ("native-query-lifetime", native_query_lifetime::fixture),
    ("native-query-lifetime-child", native_query_lifetime::child),
    ("tui-picker-restore", tui_picker_restore::peer),
    #[cfg(target_os = "macos")]
    ("tui-backpressure", tui_backpressure::fixture),
    ("rust-sdk", rust_sdk::fixture),
    ("tui-guarded-delete", tui_guarded_delete::fixture),
    ("tui-workspaces", tui_workspaces::fixture),
    ("exec-real", crate::support::real_cli::exec_real),
    ("tui-cluster-target-kubectl", tui_cluster_target::kubectl_wrapper),
    ("docker-api-1.47", tui_docker_all::docker_api_1_47),
    ("docker-images-recorded", tui_docker_images::docker_images_recorded),
    ("docker-config-root", tui_docker_config::docker_config_root),
    ("create-plugins-kubectl", tui_create_plugins::kubectl_recorded),
    ("create-plugin", tui_create_plugins::plugin),
    ("create-shadow-plugin", tui_create_plugins::shadow_plugin),
    ("release-uname", crate::support::release_driver::uname),
    ("release-preflight-gh", release_repository_preflight::gh),
    ("release-network-sudo", release_network::sudo),
    #[cfg(target_os = "macos")]
    ("workspace-live-argv", workspace_live::checks::argv_recorder),
    #[cfg(target_os = "macos")]
    ("workspace-live-exec-witness", workspace_live::exec_witness),
    #[cfg(target_os = "macos")]
    ("workspace-management-kubectl", workspace_live::checks::management_kubectl),
    ("generation-wait", generation_cleanup::waiting_executable),
    ("generation-lock-holder", generation_cleanup::lock_holder),
    ("released-install-support", crate::support::released::install_support),
    ("bootstrap-curl", bootstrap_acquire::curl_fixture),
    ("update-check-cli", update_check::cli_fixture),
];

pub fn run(args: &[String]) -> ExitCode {
    let Some((name, filters)) = args.split_first() else {
        eprintln!("{}", usage());
        return ExitCode::from(2);
    };
    match SUITES.iter().find(|(suite, _)| suite == name) {
        Some((_, main)) => main(filters),
        None => {
            eprintln!("unknown suite {name:?}\n{}", usage());
            ExitCode::from(2)
        }
    }
}

pub fn fixture(name: &str) -> Option<Fixture> {
    FIXTURES.iter().find(|(fixture, _)| *fixture == name).map(|(_, fixture)| *fixture)
}

pub fn usage() -> String {
    let names: Vec<&str> = SUITES.iter().map(|(name, _)| *name).collect();
    format!("suites: {}", names.join(" "))
}
