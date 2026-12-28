//! Which operations each platform runs (Requirement 1.3, 1.4, 3.4, 4.5, 5.8).
//!
//! A pure table: every platform's answers can be called and tested on any
//! build host. Outside macOS, `vm …` and `system …` operations are denied
//! unless listed, so an operation added later never reaches a backend that
//! does not implement it.

use crate::model::Failure;

/// How this executable runs environments, fixed by its build target.
// Each build constructs only its own platform; the table covers all three.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Platform {
    /// macOS: profile VMs under Virtualization.framework, run by the C core.
    MacVm,
    /// Linux: containers on the host kernel; Hamn manages no VM.
    LinuxHost,
    /// Windows: containers of a Docker Engine, and the WSL 2 distributions
    /// that the user already installed.
    Wsl,
}

#[cfg(target_os = "macos")]
pub const CURRENT: Platform = Platform::MacVm;
#[cfg(target_os = "linux")]
pub const CURRENT: Platform = Platform::LinuxHost;
#[cfg(windows)]
pub const CURRENT: Platform = Platform::Wsl;
#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
compile_error!("Hamn builds only for macOS, Linux and Windows");

impl Platform {
    /// The stable name reported by `capabilities` and in refusals.
    pub fn name(self) -> &'static str {
        match self {
            Platform::MacVm => "macos-vm",
            Platform::LinuxHost => "linux-host",
            Platform::Wsl => "windows-wsl",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    Supported,
    /// `reason` is one sentence a person can act on.
    Unsupported { reason: &'static str },
}

/// Whether `platform` runs `operation`, an operation name in the form of
/// `Request::operation()` (`"vm start"`, `"docker containers list"`).
/// Total: answers for any string, known or not.
pub fn support(platform: Platform, operation: &str) -> Support {
    // Docker, Kubernetes and capabilities need no Hamn VM: every platform
    // runs them. Only VM and system operations differ.
    let domain = operation.split_whitespace().next().unwrap_or("");
    if !matches!(domain, "vm" | "system") {
        return Support::Supported;
    }
    let allowed = match platform {
        Platform::MacVm => return Support::Supported,
        Platform::LinuxHost | Platform::Wsl => matches!(
            operation,
            "vm apply"
                | "vm start"
                | "vm stop"
                | "vm status"
                | "vm list"
                | "vm logs"
                | "vm delete"
                | "vm reset"
                | "vm schema"
        ),
    };
    if allowed {
        return Support::Supported;
    }
    let reason = match (platform, domain) {
        (_, "system") => "Hamn upgrades and uninstalls itself only on macOS",
        (Platform::LinuxHost, _) => {
            "Hamn manages no VM on Linux; containers run on the host's Docker Engine"
        }
        _ => "on Windows Hamn runs services in containers, and lists, starts and stops existing WSL 2 distributions",
    };
    Support::Unsupported { reason }
}

/// The failure returned instead of calling a backend: code
/// `unsupportedOnPlatform`, a message naming the platform and operation.
pub fn unsupported(platform: Platform, operation: &str, reason: &str) -> Failure {
    Failure::new(
        "unsupportedOnPlatform",
        format!("{operation} is not supported on {}: {reason}", platform.name()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::OPERATIONS;

    const ALL: [Platform; 3] = [Platform::MacVm, Platform::LinuxHost, Platform::Wsl];

    fn operations() -> impl Iterator<Item = &'static str> {
        OPERATIONS.iter().map(|(name, _)| *name)
    }

    fn vm_or_system(operation: &str) -> bool {
        operation.starts_with("vm ") || operation.starts_with("system ")
    }

    #[test]
    fn every_operation_has_a_decision_on_every_platform() {
        for platform in ALL {
            for operation in operations() {
                let _ = support(platform, operation);
            }
        }
    }

    #[test]
    fn every_platform_supports_docker_and_k8s() {
        for platform in ALL {
            for operation in operations().filter(|op| op.starts_with("docker ") || op.starts_with("k8s ")) {
                assert_eq!(support(platform, operation), Support::Supported, "{platform:?} {operation}");
            }
            assert_eq!(support(platform, "capabilities"), Support::Supported, "{platform:?}");
        }
    }

    #[test]
    fn mac_vm_supports_every_operation() {
        for operation in operations() {
            assert_eq!(support(Platform::MacVm, operation), Support::Supported, "{operation}");
        }
    }

    #[test]
    fn linux_host_supports_what_a_service_needs() {
        let allowed = [
            "vm apply", "vm start", "vm stop", "vm status", "vm list", "vm logs", "vm delete", "vm reset", "vm schema",
        ];
        for operation in allowed {
            assert!(operations().any(|name| name == operation), "{operation} must be in OPERATIONS");
            assert_eq!(support(Platform::LinuxHost, operation), Support::Supported, "{operation}");
        }
        for operation in operations().filter(|op| vm_or_system(op) && !allowed.contains(op)) {
            assert!(
                matches!(support(Platform::LinuxHost, operation), Support::Unsupported { .. }),
                "{operation}"
            );
        }
    }

    #[test]
    fn wsl_supports_what_a_service_needs() {
        let allowed = [
            "vm apply", "vm start", "vm stop", "vm status", "vm list", "vm logs", "vm delete", "vm reset", "vm schema",
        ];
        for operation in allowed {
            assert_eq!(support(Platform::Wsl, operation), Support::Supported, "{operation}");
        }
        let refused: Vec<_> = operations().filter(|op| vm_or_system(op) && !allowed.contains(op)).collect();
        for operation in ["vm create", "vm configure", "vm env", "vm access", "system upgrade"] {
            assert!(refused.contains(&operation), "{operation} must be in OPERATIONS");
        }
        for operation in refused {
            assert!(matches!(support(Platform::Wsl, operation), Support::Unsupported { .. }), "{operation}");
        }
    }

    #[test]
    fn non_mac_platforms_deny_unknown_vm_and_system_operations() {
        for platform in [Platform::LinuxHost, Platform::Wsl] {
            for operation in ["vm future-op", "system future-op"] {
                assert!(
                    matches!(support(platform, operation), Support::Unsupported { .. }),
                    "{platform:?} {operation}"
                );
            }
        }
    }

    #[test]
    fn unsupported_failure_names_platform_and_operation() {
        let failure = unsupported(Platform::LinuxHost, "vm env", "a reason");
        assert_eq!(failure.code, "unsupportedOnPlatform");
        assert!(failure.message.contains("linux-host"), "{}", failure.message);
        assert!(failure.message.contains("vm env"), "{}", failure.message);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn current_platform_is_mac_vm_on_macos() {
        assert_eq!(CURRENT, Platform::MacVm);
    }

    #[test]
    fn capabilities_reports_current_platform() {
        let described = crate::capabilities::describe();
        assert_eq!(described["platform"], CURRENT.name());
        let operations = described["operations"].as_array().expect("operations array");
        assert!(!operations.is_empty());
        for operation in operations {
            assert!(operation["name"].is_string(), "{operation}");
        }
    }
}
