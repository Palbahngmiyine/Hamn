//! The processes that hold the address of a service and run it, as modes of
//! this program: which one each system has, and their arguments. They are
//! started by systemd or by Hamn and never by a user, so a refusal is a line on
//! standard error and exit code 2. The other codes are those of the modes.
use super::{resident, systemd};
use crate::{
    model::{Failure, Result},
    platform::{Platform, unsupported},
};
use tokio_util::sync::CancellationToken;

#[derive(Debug, PartialEq, Eq)]
pub enum Mode<'a> {
    /// `service-run NAME`: one service, on the sockets that systemd gives.
    Run(&'a str),
    /// `service-clean NAME`: what systemd starts after the end of a run.
    Clean(&'a str),
    /// `service-host [--login]`: all open services of a home.
    Host { login: bool },
}

/// `arguments` are those after the name of the mode.
pub fn parse<'a>(platform: Platform, mode: &str, arguments: &'a [String]) -> Result<Mode<'a>> {
    let usage = match (platform, mode) {
        (Platform::LinuxHost, "service-run" | "service-clean") => "NAME",
        (Platform::LinuxHost | Platform::Wsl, "service-host") => "[--login]",
        (Platform::Wsl, "service-run" | "service-clean") => {
            return Err(unsupported(platform, mode, "service-host runs the services there"));
        }
        _ => return Err(unsupported(platform, mode, "the C virtualization core runs only on macOS")),
    };
    match (mode, arguments) {
        ("service-run", [name]) => Ok(Mode::Run(name)),
        ("service-clean", [name]) => Ok(Mode::Clean(name)),
        ("service-host", []) => Ok(Mode::Host { login: false }),
        ("service-host", [flag]) if flag == "--login" => Ok(Mode::Host { login: true }),
        _ => Err(Failure::new("invalidRequest", format!("usage: hamn {mode} {usage}"))),
    }
}

/// Runs until the mode ends, and returns its exit code. Each makes a runtime of
/// its own, so none may be there yet.
pub fn run(mode: Mode) -> i32 {
    match mode {
        Mode::Run(name) => systemd::service_run(name),
        Mode::Clean(name) => systemd::service_clean(name),
        Mode::Host { login } => resident::service_host(login),
    }
}

/// The exit code of a mode, 1 after a failure, which is told on standard error.
pub(super) fn finish(mode: impl Future<Output = Result<i32>>) -> i32 {
    // A worker runs a whole wake, which takes more of the stack on Windows than
    // the 2 MiB that a worker has otherwise.
    let runtime =
        tokio::runtime::Builder::new_multi_thread().worker_threads(2).thread_stack_size(8 << 20).enable_all().build();
    let runtime = runtime.expect("async runtime");
    let code = runtime.block_on(mode);
    // Without a wait for a call that still blocks a thread.
    runtime.shutdown_background();
    code.unwrap_or_else(|failure| {
        eprintln!("hamn: {}", failure.message);
        1
    })
}
/// Fires at the signals that ask a process to end.
#[cfg(unix)]
pub(super) fn told_to_stop() -> Result<CancellationToken> {
    use tokio::signal::unix::{SignalKind, signal};
    let stop = CancellationToken::new();
    for kind in [SignalKind::terminate(), SignalKind::interrupt()] {
        let mut asked = signal(kind)
            .map_err(|error| Failure::new("operationFailed", format!("cannot wait for signals: {error}")))?;
        let stop = stop.clone();
        tokio::spawn(async move {
            asked.recv().await;
            stop.cancel();
        });
    }
    Ok(stop)
}
/// Fires when the window is closed, the user logs out or Windows ends.
#[cfg(windows)]
pub(super) fn told_to_stop() -> Result<CancellationToken> {
    use tokio::signal::windows;
    let failed = |error| Failure::new("operationFailed", format!("cannot wait for signals: {error}"));
    let stop = CancellationToken::new();
    macro_rules! at {
        ($($kind:ident)*) => {$(
            let mut asked = windows::$kind().map_err(failed)?;
            let told = stop.clone();
            tokio::spawn(async move {
                asked.recv().await;
                told.cancel();
            });
        )*};
    }
    at!(ctrl_c ctrl_break ctrl_close ctrl_logoff ctrl_shutdown);
    Ok(stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_system_has_its_modes_with_their_arguments() {
        use Platform::{LinuxHost, MacVm, Wsl};
        let web = &["web"][..];
        for (platform, mode, arguments, expected) in [
            (LinuxHost, "service-run", web, Ok(Mode::Run("web"))),
            (LinuxHost, "service-clean", web, Ok(Mode::Clean("web"))),
            (LinuxHost, "service-host", &[], Ok(Mode::Host { login: false })),
            (Wsl, "service-host", &["--login"], Ok(Mode::Host { login: true })),
            (LinuxHost, "service-run", &[], Err("invalidRequest")),
            (LinuxHost, "service-run", &["web", "0123456789abcdef"], Err("invalidRequest")),
            (LinuxHost, "service-clean", &[], Err("invalidRequest")),
            (Wsl, "service-host", web, Err("invalidRequest")),
            (Wsl, "service-host", &["--login", "--login"], Err("invalidRequest")),
            (Wsl, "service-run", web, Err("unsupportedOnPlatform")),
            (Wsl, "service-clean", web, Err("unsupportedOnPlatform")),
            (MacVm, "service-host", &[], Err("unsupportedOnPlatform")),
            (MacVm, "service-clean", web, Err("unsupportedOnPlatform")),
            (LinuxHost, "vmrun", &[], Err("unsupportedOnPlatform")),
            (Wsl, "__core-worker", &[], Err("unsupportedOnPlatform")),
        ] {
            let owned: Vec<String> = arguments.iter().map(|text| text.to_string()).collect();
            let parsed = parse(platform, mode, &owned);
            assert_eq!(
                parsed.map_err(|failure| failure.code),
                expected.map_err(str::to_owned),
                "{platform:?} {mode} {arguments:?}"
            );
        }
    }
}
