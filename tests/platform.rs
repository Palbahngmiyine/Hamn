//! Run the built binary with an isolated home and a deliberately absent Engine.
//! The hosted jobs select tests by their fully qualified `platform::` name.
#[cfg(not(target_os = "macos"))]
mod platform {
    use serde_json::Value;
    use std::path::PathBuf;
    use std::time::Duration;

    struct Home(PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn mac_vm_access_is_neither_advertised_as_supported_nor_dispatched() {
        let path = std::env::temp_dir().join(format!("hamn-access-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let home = Home(path);
        for args in [&["capabilities"][..], &["vm", "access", "--workspace", "."]] {
            let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_hamn"));
            cmd.env("HOME", &home.0)
                .env("USERPROFILE", &home.0)
                .current_dir(&home.0)
                .arg("--headless")
                .args(args)
                .kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(10), cmd.output())
                .await
                .expect("headless request did not exit")
                .unwrap();
            let response: Value = serde_json::from_slice(&output.stdout).unwrap();
            if args[0] == "capabilities" {
                assert!(output.status.success(), "{response}");
                let supported = response["data"]["supportedOperations"].as_array().unwrap();
                assert!(supported.iter().any(|name| name == "vm list"));
                assert!(!supported.iter().any(|name| name == "vm access"));
            } else {
                assert_eq!(output.status.code(), Some(1), "{response}");
                assert_eq!(response["error"]["code"], "unsupportedOnPlatform");
            }
        }
    }

    /// Without a service the resident process has nothing to hold, and what only
    /// a service has is not looked for among the distributions of Windows.
    #[tokio::test]
    async fn a_home_without_services_keeps_no_process() {
        let path = std::env::temp_dir().join(format!("hamn-no-services-{}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        let home = Home(path);
        for (args, code) in [
            (&["service-host"][..], 0),
            (&["--headless", "vm", "logs", "--profile", "web"], 1),
            // As on macOS, for scripts that clean up; on Windows the name can be
            // that of a distribution, which Hamn does not delete.
            (&["--headless", "vm", "delete", "--profile", "web", "--yes"], i32::from(cfg!(windows))),
            (&["--headless", "vm", "schema"], 0),
        ] {
            let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_hamn"));
            cmd.env("HOME", &home.0).env("USERPROFILE", &home.0).args(args).kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(20), cmd.output())
                .await
                .unwrap_or_else(|_| panic!("{args:?} did not exit"))
                .unwrap();
            assert_eq!(output.status.code(), Some(code), "{args:?} {output:?}");
            if code == 1 {
                let response: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(response["error"]["code"], "notFound", "{args:?} {response}");
            }
        }
    }

    #[tokio::test]
    async fn headless_host_requests_reach_only_the_selected_engine() {
        let id = std::process::id();
        let path = std::env::temp_dir().join(format!("hamn-host-{id}"));
        std::fs::create_dir(&path).unwrap();
        let home = Home(path);
        #[cfg(windows)]
        let endpoint = format!("npipe:////./pipe/hamn-absent-{id}");
        #[cfg(unix)]
        let endpoint = format!("unix://{}/absent.sock", home.0.display());
        for (args, code) in [
            (vec!["list"], "dockerUnreachable"),
            (vec!["stop", "web", "--yes"], "invalidRequest"),
            (
                vec!["stop", "web", "--profile", "Debian", "--yes"],
                "invalidRequest",
            ),
            (
                vec!["stop", "web", "--host-engine", "--yes"],
                "dockerUnreachable",
            ),
        ] {
            let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_hamn"));
            cmd.env("HOME", &home.0)
                .env("USERPROFILE", &home.0)
                .env("DOCKER_HOST", &endpoint)
                .args(["--headless", "docker", "containers"])
                .args(&args)
                .kill_on_drop(true);
            let output = tokio::time::timeout(Duration::from_secs(10), cmd.output())
                .await
                .expect("headless request did not exit")
                .unwrap();
            assert_eq!(output.status.code(), Some(1), "{args:?}");
            let response: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(response["error"]["code"], code, "{args:?} {response}");
            if code == "dockerUnreachable" {
                assert!(
                    response["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains(&endpoint)
                );
            }
        }
    }
}
