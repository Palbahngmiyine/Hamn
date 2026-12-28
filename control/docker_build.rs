//! `docker buildx build` in one Docker Engine: the command line and the
//! environment of the Docker CLI, for a build and for Docker's check of one.
//! Every system uses it. The caller chooses the engine and an empty folder to
//! work in, and knows what becomes of the image; `build_text` runs the command.
//!
//! - The build runs in the engine at `endpoint` and nowhere else: the builder is
//!   the one of that engine, and the variables with which the user picks another
//!   one are left out. The user's Docker configuration stays, for registry
//!   logins.
//! - A definition can come from elsewhere, so none of its names becomes a
//!   variable of the Docker CLI, which runs on this computer, and buildx is told
//!   not to run git in the context.
//! - No value of a secret is on a command line, which other users of this
//!   computer can see. One of `args` is.
use crate::{
    build_text::{Limit, Log, findings, not_checked, run},
    model::{Failure, Result},
};
use serde_json::Value;
use std::{ffi::OsString, path::PathBuf};
use tokio::process::Command;

/// Is on every image that is built here. Docker deletes an image with its last
/// tag, and knows images by their content: without a label one that the user
/// built of the same files, and gave no name, would be the same image and go
/// with the temporary tag. It is always the same, so that an unchanged build
/// has an unchanged ID.
///
/// It proves nothing. Whatever is built from an image with it, or committed from
/// its container, has it too, and is the same image as Hamn's when both are built
/// of the same files. So a caller looks at what is there before a build, and only
/// what was not there is Hamn's to remove.
pub const LABEL: &str = "dev.hamn.build";
pub const BUILT: &str = "1";

/// Variables that decide where the Docker CLI works, or how. They are left
/// out of its environment.
pub const DOCKER_SETTINGS: [&str; 11] = [
    "DOCKER_HOST", "DOCKER_CONTEXT", "DOCKER_TLS", "DOCKER_TLS_VERIFY", "DOCKER_CERT_PATH", "DOCKER_API_VERSION",
    "DOCKER_DEFAULT_PLATFORM", "DOCKER_CUSTOM_HEADERS", "DOCKER_BUILDKIT", "BUILDX_BUILDER", "BUILDKIT_PROGRESS",
];
/// Folders of the user's Docker configuration. Docker takes a relative one from
/// where it works, which is not where the user is.
const DOCKER_FOLDERS: [&str; 2] = ["DOCKER_CONFIG", "BUILDX_CONFIG"];

/// The Docker CLI, bound to one engine.
pub struct Cli {
    /// `docker`, which PATH finds, or a program that leads to one elsewhere.
    pub program: OsString,
    /// What that program needs before the arguments of `docker`; it has to set
    /// there what `command` sets here. Empty for `docker` itself.
    pub before: Vec<String>,
    /// Of the engine, as DOCKER_HOST has it.
    pub endpoint: String,
    /// Empty, so that neither a relative entry of PATH nor the `cwd://` of a
    /// build policy, which buildx loads from beside the Dockerfile, leads to a
    /// file of the user.
    pub folder: PathBuf,
}
impl Cli {
    pub fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(&self.program);
        for name in DOCKER_SETTINGS {
            command.env_remove(name);
        }
        for name in DOCKER_FOLDERS {
            // An empty one counts as none.
            if let Some(folder) = std::env::var_os(name).filter(|folder| !folder.is_empty())
                && let Ok(folder) = std::path::absolute(folder)
            {
                command.env(name, folder);
            }
        }
        // buildx looks for git unless both say no.
        command.env("BUILDX_GIT_INFO", "0").env("BUILDX_GIT_LABELS", "0");
        command.current_dir(&self.folder).env("DOCKER_HOST", &self.endpoint);
        if !self.before.is_empty() {
            // As `wsl_parse::wsl_command`: for what wsl.exe itself has to say.
            command.env("WSL_UTF8", "1");
        }
        command.args(&self.before).args(arguments);
        command
    }

    pub async fn has_buildx(&self, log: &mut Log, limit: &Limit<'_>) -> Result<()> {
        let (status, _) = run(self.command(&["buildx", "version"]), log, limit).await?;
        if !status.success() {
            return Err(Failure::new("cliUnavailable", format!("docker buildx: building an image needs the buildx plugin of the Docker CLI: {}", log.reason(status))));
        }
        Ok(())
    }
}

/// How a build gets the value of a secret. Never on the command line, which other
/// users of this computer can see.
pub enum Secret {
    /// In the environment of the Docker CLI.
    Value(OsString),
    /// The path of a file that holds it, as the Docker CLI finds it. The caller
    /// removes it.
    #[cfg_attr(all(target_os = "macos", not(test)), allow(dead_code, reason = "for a distribution of WSL"))]
    File(String),
}
/// The value of each name in the environment of this process.
pub fn secrets<'a>(names: impl Iterator<Item = &'a str>) -> Result<Vec<(String, OsString)>> {
    let mut secrets = Vec::new();
    let mut missing = Vec::new();
    for name in names {
        match std::env::var_os(name) {
            Some(value) => secrets.push((name.to_owned(), value)),
            None => missing.push(name),
        }
    }
    if !missing.is_empty() {
        return Err(Failure::new("invalidRequest", format!("spec.image.build.secrets: the environment of vm apply has no {}", missing.join(", "))));
    }
    Ok(secrets)
}

/// A tag that nobody else uses. The domain cannot exist, so no image is
/// pushed to it or pulled from it by mistake.
pub fn temporary_tag(random: [u8; 16]) -> String {
    let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{TEMPORARY}{token}")
}
/// How each `temporary_tag` begins.
pub const TEMPORARY: &str = "hamn.invalid/build:";

/// Both paths are absolute; the caller has checked what a build may read.
pub struct Build {
    pub cli: Cli,
    /// `linux/arm64`; `None`: that of the engine.
    pub platform: Option<&'static str>,
    pub context: String,
    pub dockerfile: String,
    pub args: Vec<(String, String)>,
    pub secrets: Vec<(String, Secret)>,
}
impl Build {
    /// `docker buildx build`, but for the context. "default" is the builder of
    /// the engine itself; no other can have that name.
    fn buildx(&self) -> Command {
        let mut command = self.cli.command(&["buildx", "build", "--builder", "default"]);
        if let Some(platform) = self.platform {
            command.args(["--platform", platform]);
        }
        command.args(["--progress", "plain", "--file", &self.dockerfile]);
        // On the command line and not in the environment, where a name of the
        // definition such as DYLD_INSERT_LIBRARIES would act on this computer.
        for (name, value) in &self.args {
            command.args(["--build-arg", &format!("{name}={value}")]);
        }
        command
    }

    /// Builds the image and tags it. Without attestations, which hold times, an
    /// unchanged build has an unchanged ID.
    pub async fn run(&self, tag: &str, limit: &Limit<'_>, log: &mut Log) -> Result<()> {
        let mut command = self.buildx();
        command.args(["--load", "--provenance=false", "--sbom=false", "--label", &format!("{LABEL}={BUILT}"), "--tag", tag]);
        // The variable has a name of Hamn's own, as above.
        for (index, (name, secret)) in self.secrets.iter().enumerate() {
            let variable = format!("HAMN_BUILD_SECRET_{index}");
            match secret {
                Secret::Value(value) => {
                    command.args(["--secret", &format!("id={name},env={variable}")]).env(variable, value)
                }
                Secret::File(path) => command.args(["--secret", &format!("id={name},src={path}")]),
            };
        }
        command.args(["--", &self.context]);
        let (status, _) = run(command, log, limit).await?;
        if !status.success() {
            return Err(Failure::new("operationFailed", format!("the image was not built: {}", log.reason(status))));
        }
        Ok(())
    }

    /// Docker's own check of the Dockerfile, which builds nothing.
    pub async fn check(&self, limit: &Limit<'_>, log: &mut Log) -> Value {
        let mut command = self.buildx();
        command.args(["--call", "check,format=json", "--", &self.context]);
        match run(command, log, limit).await {
            // It ends with 1 for warnings as well as for an error.
            Ok((status, answer)) => match serde_json::from_slice::<Value>(&answer) {
                Ok(answer) if answer.is_object() => findings(&answer, &log.secrets),
                _ => not_checked(log.reason(status)),
            },
            Err(failure) => limit.not_checked(failure),
        }
    }
}
