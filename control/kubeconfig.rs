use crate::model::{Failure, Request, Result};
use kube::{
    Client, Config,
    config::{ExecInteractiveMode, KubeConfigOptions, Kubeconfig},
};
use serde_json::{Value, json};
use std::{ffi::OsString, path::PathBuf};

/// Read the explicit file, otherwise KUBECONFIG, otherwise ~/.kube/config.
/// Windows consoles can provide only USERPROFILE. Never turn an empty
/// Windows home into a relative path under the current working directory.
pub fn load(request: &Request) -> Result<Kubeconfig> {
    load_from(request, cfg!(windows), |name| std::env::var_os(name))
}

fn load_from(
    request: &Request,
    windows: bool,
    var: impl Fn(&str) -> Option<OsString>,
) -> Result<Kubeconfig> {
    let explicit = request.kubeconfig.is_some();
    let paths: Vec<PathBuf> = if let Some(path) = &request.kubeconfig {
        vec![path.into()]
    } else if let Some(paths) = var("KUBECONFIG").filter(|p| !p.is_empty()) {
        std::env::split_paths(&paths)
            .filter(|p| !p.as_os_str().is_empty())
            .collect()
    } else {
        let home = if windows {
            var("HOME")
                .filter(|p| !p.is_empty())
                .or_else(|| var("USERPROFILE").filter(|p| !p.is_empty()))
                .ok_or_else(|| {
                    Failure::new(
                        "configurationInvalid",
                        "neither HOME nor USERPROFILE is set",
                    )
                })?
        } else {
            var("HOME").ok_or_else(|| Failure::new("configurationInvalid", "HOME is not set"))?
        };
        vec![PathBuf::from(home).join(".kube/config")]
    };
    if paths.len() > 32 {
        return Err(Failure::new(
            "configurationInvalid",
            "too many kubeconfig files",
        ));
    }
    let mut config = Kubeconfig::default();
    let mut bytes = 0;
    for path in paths {
        let metadata = match std::fs::metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !explicit => {
                continue;
            }
            Err(_) => {
                return Err(Failure::new(
                    "configurationInvalid",
                    "cannot read kubeconfig file",
                ));
            }
        };
        bytes += metadata.len();
        if !metadata.is_file() || bytes > 4 * 1024 * 1024 {
            return Err(Failure::new(
                "configurationInvalid",
                "kubeconfig exceeds the 4 MiB limit or is not a file",
            ));
        }
        let next = Kubeconfig::read_from(&path).map_err(|_| {
            Failure::new(
                "configurationInvalid",
                "invalid kubeconfig; credentials are omitted from this error",
            )
        })?;
        config = config
            .merge(next)
            .map_err(|_| Failure::new("configurationInvalid", "cannot merge kubeconfig files"))?;
    }
    Ok(config)
}

pub fn contexts(config: &Kubeconfig) -> Value {
    json!(
        config
            .contexts
            .iter()
            .map(|entry| {
                let context = entry.context.as_ref();
                json!({"name":entry.name,"cluster":context.map(|v| &v.cluster),
            "namespace":context.and_then(|v| v.namespace.as_deref()).unwrap_or("default"),
            "current":config.current_context.as_ref() == Some(&entry.name)})
            })
            .collect::<Vec<_>>()
    )
}

pub async fn client(request: &Request, mut config: Kubeconfig) -> Result<(Client, String)> {
    let selected = request
        .context
        .as_ref()
        .ok_or_else(|| Failure::new("invalidRequest", "--context required"))?;
    let context = config
        .contexts
        .iter()
        .find(|c| &c.name == selected)
        .and_then(|c| c.context.as_ref())
        .ok_or_else(|| Failure::new("contextNotFound", "selected context is unavailable"))?;
    let user = context.user.clone();
    for info in &mut config.auth_infos {
        if user.as_ref() != Some(&info.name) {
            continue;
        }
        if let Some(exec) = info.auth_info.as_mut().and_then(|i| i.exec.as_mut()) {
            if exec.interactive_mode == Some(ExecInteractiveMode::Always) {
                return Err(Failure::new(
                    "authenticationRequired",
                    "authenticate outside Hamn before using this context",
                ));
            }
            // Neither frontend lets an auth subprocess consume terminal input.
            exec.interactive_mode = Some(ExecInteractiveMode::Never);
        }
    }
    let options = KubeConfigOptions {
        context: Some(selected.clone()),
        ..Default::default()
    };
    let mut config = Config::from_custom_kubeconfig(config, &options)
        .await
        .map_err(|_| {
            Failure::new(
                "configurationInvalid",
                "cannot configure the selected Kubernetes context",
            )
        })?;
    config.connect_timeout = Some(std::time::Duration::from_secs(10));
    config.read_timeout = Some(std::time::Duration::from_secs(30));
    // A transient response must not silently replay a user-approved mutation.
    config.default_retry = false;
    let namespace = request
        .namespace
        .clone()
        .unwrap_or_else(|| config.default_namespace.clone());
    crate::exec_auth::resolve(&mut config).await?;
    let client = Client::try_from(config).map_err(|_| {
        Failure::new(
            "authenticationFailed",
            "cannot initialize Kubernetes authentication",
        )
    })?;
    Ok((client, namespace))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn context_listing_omits_credentials_and_preserves_current_context() {
        let config = Kubeconfig::from_yaml("apiVersion: v1\nkind: Config\ncurrent-context: dev\ncontexts:\n- name: dev\n  context:\n    cluster: cluster\n    user: admin\nusers:\n- name: admin\n  user:\n    token: secret-token\n").unwrap();
        let result = contexts(&config);
        assert_eq!(result[0]["name"], "dev");
        assert_eq!(result[0]["current"], true);
        assert!(!result.to_string().contains("secret-token"));
        assert_eq!(config.current_context.as_deref(), Some("dev"));
    }
}

#[cfg(test)]
mod platform {
    use super::*;

    struct Home(PathBuf);

    impl Drop for Home {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn fixture(case: &str) -> Home {
        let root = std::env::temp_dir().join(format!("hamn kube {case}-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let home = Home(root);
        std::fs::create_dir(home.0.join(".kube")).unwrap();
        std::fs::write(
            home.0.join(".kube/config"),
            "apiVersion: v1\nkind: Config\ncurrent-context: office\ncontexts:\n- name: office\n  context:\n    cluster: local\n",
        )
        .unwrap();
        home
    }

    #[test]
    fn windows_kubeconfig_uses_userprofile_when_home_is_missing_or_empty() {
        let home = fixture("home");
        for value in [None, Some(OsString::new())] {
            let config = load_from(&Request::default(), true, |name| match name {
                "HOME" => value.clone(),
                "USERPROFILE" => Some(home.0.clone().into_os_string()),
                _ => Some(OsString::new()),
            })
            .unwrap();
            assert_eq!(contexts(&config)[0]["name"], "office");
        }
    }

    #[test]
    fn windows_kubeconfig_keeps_explicit_environment_and_home_priority() {
        let home = fixture("priority");
        let path = home.0.join(".kube/config");
        for source in ["explicit", "KUBECONFIG", "HOME"] {
            let request = Request {
                kubeconfig: (source == "explicit").then(|| path.to_str().unwrap().into()),
                ..Request::default()
            };
            let config = load_from(&request, true, |name| match name {
                "KUBECONFIG" if source == "HOME" => None,
                "KUBECONFIG" if source == name => Some(path.clone().into_os_string()),
                "HOME" if source == name => Some(home.0.clone().into_os_string()),
                _ => panic!("unexpected lookup of {name} with {source} configured"),
            })
            .unwrap();
            assert_eq!(config.current_context.as_deref(), Some("office"));
        }
    }

    #[test]
    fn missing_home_fails_without_reading_a_relative_config() {
        for windows in [false, true] {
            let error = load_from(&Request::default(), windows, |name| match name {
                "HOME" | "USERPROFILE" if windows => Some(OsString::new()),
                "USERPROFILE" => panic!("Unix must ignore USERPROFILE"),
                _ => None,
            })
            .unwrap_err();
            assert_eq!(error.code, "configurationInvalid");
        }
    }
}
