use crate::model::{OPERATIONS, Request};
use crate::platform::{CURRENT, Platform, Support, support};
use serde_json::{Value, json};

/// `operations` lists every registered operation on every platform;
/// `supportedOperations` names the ones this build's `platform` runs, always
/// a subset of the `operations` names so each has a schema there. The
/// `capabilities` listing itself is in neither, as before.
pub fn describe() -> Value {
    describe_for(CURRENT)
}

fn describe_for(platform: Platform) -> Value {
    let supported: Vec<_> = OPERATIONS
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| support(platform, name) == Support::Supported)
        .collect();
    let mut described = json!({"operations": OPERATIONS.iter().map(|(name, mutation)| operation_for(name, *mutation, platform)).collect::<Vec<_>>(),
        "platform": platform.name(), "supportedOperations": supported,
        "formats": ["json", "ndjson"], "schemaVersion": 1,
        "invocation": "hamn --headless <operation> [--<argument> <value>]; vm operations name their VM with --profile <name>, vm up and vm down their directory with --workspace <path>",
        "runAsService": "To run an image, or an app with a Dockerfile, as a service on macOS: vm schema shows the definition file to write, with an example; vm apply --profile <name> --file <file> --dry-run checks it, and vm apply --profile <name> --file <file> --start --yes builds the image and starts the service. It sleeps when unused if idleSeconds is set, and vm status tells how it is.",
        "confirmation": "Mutations require explicit targets and --yes. TUI always confirms the target and impact.",
        "cancellation": "Timeout and cancellation do not undo accepted mutations, except that vm apply --start goes back to the previous version; uncertain mutation results use outcomeUnknown."});
    if platform == Platform::LinuxHost {
        for (member, text) in [
            ("invocation", "hamn --headless <operation> [--<argument> <value>]; vm operations name their service with --profile <name>"),
            ("runAsService", "To run an image, or an app with a Dockerfile, as a service on Linux: vm schema shows the definition file to write, with an example; vm apply --profile <name> --file <file> --dry-run checks it, and vm apply --profile <name> --file <file> --start --yes builds the image and starts the service. A service is a container of the Docker Engine of this computer (Docker 25 or later); one on another computer is refused. It sleeps when unused if idleSeconds is set, and vm status tells how it is."),
            ("serviceIsolation", "A service is a container and shares the kernel of the engine's computer with every other container; on macOS it has a VM of its own. It has the default rights of a Docker container without CAP_NET_RAW, a network of its own, no folder of the host and no published port. Programs on this computer can reach it by its IP address, also without listen. Services reach each other only by the names in connects, unless the engine lets containers reach 127.0.0.1 of this computer, as a rootless one can be set to do; vm apply tells it then. The values of env and secretEnv can be read with docker inspect by everyone who can use the engine."),
            ("addressHeldBy", "While a service sleeps, a socket of the systemd user manager holds its address, and no process of Hamn runs. Without a systemd user manager the process hamn service-host holds the addresses of all services; when it ends, none of them wakes until the next vm start. Without loginctl enable-linger the user manager ends at the last logout, and the addresses with it. vm status tells which one in openedBy."),
        ] {
            described[member] = text.into();
        }
        described["notApplied"] = json!({
            "rootGiB": "The engine sets no limit on the disk of a container.",
            "data.sizeGiB": "The engine sets no limit on a volume. The number still cannot change.",
            "cpus": "More than the engine has are lowered to what it has; an engine without a CPU limit sets none.",
            "swap": "On an engine without a swap limit a service can use swap beyond memoryMiB.",
        });
    }
    described
}

#[cfg(test)]
fn operation(name: &str, mutation: bool) -> Value {
    operation_for(name, mutation, CURRENT)
}

fn operation_for(name: &str, mutation: bool, platform: Platform) -> Value {
    let words: Vec<_> = name.split_whitespace().collect();
    let domain = words[0];
    let action = *words.last().unwrap();
    let resource = words.get(1).copied().unwrap_or("");
    let upgrade = matches!(name, "system upgrade");
    let apply = name == "vm apply";
    let access = name == "vm access";
    let vm_logs = name == "vm logs";
    let workspace = matches!(name, "vm up" | "vm down");
    // Every supported operation of Linux is one on a service.
    let linux_service = platform == Platform::LinuxHost && domain == "vm" && support(platform, name) == Support::Supported;
    let namespaced = domain == "k8s" && !matches!(resource, "contexts" | "namespaces" | "nodes");
    let mut properties = serde_json::Map::new();
    let mut required = Vec::new();
    let mut add = |flag: &str, schema: Value, mandatory: bool| {
        properties.insert(flag.into(), schema);
        if mandatory {
            required.push(flag.to_owned());
        }
    };
    add(
        "timeout",
        json!({"type":"integer", "minimum":1, "maximum":3600, "default":600, "description":"Overall operation timeout in seconds"}),
        false,
    );
    if mutation {
        add(
            "yes",
            json!({"type":"boolean", "const":true, "description":"Confirms the operation, which its impact describes"}),
            !upgrade && !apply,
        );
    }
    let host_docker = domain == "docker" && platform != Platform::MacVm;
    if host_docker {
        add(
            "host-engine",
            json!({"type":"boolean","const":true,"description":"Use DOCKER_HOST or the host default. Reads use this engine unless a context is selected."}),
            false,
        );
    } else if matches!(domain, "vm" | "docker") && !matches!(name, "vm list" | "vm schema") && !workspace {
        add(
            "profile",
            if platform == Platform::Wsl {
                json!({"type":"string", "minLength":1, "maxLength":63, "pattern":"^[A-Za-z0-9._-]+$", "not":{"enum":["cache",".",".."]}, "description":"Name of the WSL distribution, as vm list shows it"})
            } else {
                json!({"type":"string", "minLength":1, "maxLength":63, "pattern":"^[A-Za-z0-9_-]+$", "not":{"const":"cache"}, "description": if linux_service { "Name of the service, as vm list shows it" } else { "Name of the VM, a Docker VM or a service, as vm list shows it" }})
            },
            domain == "vm" && !access,
        );
    }
    if domain == "docker" {
        add(
            "context",
            json!({"type":"string", "minLength":1, "maxLength":253, "pattern":"^[^\\u0000-\\u001F\\u007F-\\u009F]+$", "description": if host_docker { "Explicit Docker CLI context, exclusive with host-engine" } else { "Explicit external Docker context, exclusive with profile; requires Docker CLI" }}),
            false,
        );
        add(
            "docker-config",
            json!({"type":"string", "minLength":1, "description":"Docker CLI configuration directory; requires context"}),
            false,
        );
    }
    if domain == "k8s" {
        add(
            "kubeconfig",
            json!({"type":"string", "description":"Explicit kubeconfig file; otherwise KUBECONFIG then ~/.kube/config"}),
            false,
        );
        if resource != "contexts" {
            add("context", json!({"type":"string", "minLength":1}), true);
        }
        if namespaced {
            add(
                "namespace",
                json!({"type":"string", "maxLength":63, "pattern":"^[a-z0-9]([-a-z0-9]*[a-z0-9])?$", "description":"Read default: selected context namespace, then default"}),
                mutation,
            );
            if action == "list" {
                add(
                    "all-namespaces",
                    json!({"type":"boolean", "default":false}),
                    false,
                );
            }
        }
    }
    if matches!(domain, "docker" | "k8s") && action != "list" {
        add(
            "name",
            json!({"type":"string", "minLength":1, "maxLength":253, "pattern":"^[A-Za-z0-9_.-]+$", "description":"Resource name or Docker container ID; also accepted as the fourth positional argument"}),
            true,
        );
        if domain == "k8s" {
            add(
                "uid",
                json!({"type":"string", "description":"Reject if the selected resource UID has changed"}),
                false,
            );
        }
    }
    if domain == "vm" && matches!(action, "create" | "configure" | "start" | "up")
        && !(platform != Platform::MacVm && action == "start") {
        for (flag, unit) in [
            ("cpu", "virtual CPUs"),
            ("memory", "GiB of memory"),
            ("disk", "GiB of disk capacity"),
        ] {
            add(
                flag,
                json!({"type":"integer", "minimum":1, "description":unit}),
                false,
            );
        }
    }
    if matches!(name, "vm create" | "vm configure") {
        add(
            "rosetta",
            json!({"type":"boolean", "const":false, "description":"Rosetta support was removed: false clears the rosetta: true an earlier Hamn stored, and true is refused; omitted keeps the profile's setting"}),
            false,
        );
    }
    if apply {
        add(
            "file",
            json!({"type":"string", "minLength":1, "description":if linux_service { "Definition file: one YAML document with apiVersion hamn/v1, kind Service and metadata.name equal to profile (vm schema shows its spec and an example); a regular file of at most 65536 bytes, standard input is not read" } else { "Definition file: one YAML document with apiVersion hamn/v1, metadata.name equal to profile, and kind Profile (a Docker VM: spec holds the config.yaml settings, and omitted keys take their defaults) or Service (a VM that runs one image and sleeps when unused: vm schema shows its spec and an example); a regular file of at most 65536 bytes, standard input is not read" }}),
            true,
        );
        add(
            "dry-run",
            json!({"type":"boolean", "default":false, "description":if linux_service { "Report the action and the changes without writing or starting anything; no --yes required. action is create, configure, none or unknown: the definition is unchanged, and only the build tells whether the image is. It asks the Docker Engine for the image and for Docker's check of image.build. warnings say what the change would lose, interrupt or be refused for, such as the files outside the data volume. version is the stored definition, the same value as definitionVersion of vm status" } else { "Report the action and the changes without writing or starting anything; no --yes required. action is create, configure, none, or for a service unknown: the definition is unchanged, and only the build tells whether the image is. For a service it asks the Docker VM, if that runs, for the image and for Docker's check of image.build (buildCheck); rootDisk and warnings say what the change would lose, interrupt or be refused for. For a service, version is the stored definition, the same value as definitionVersion of vm status; definitionVersion here is the hash of the file, and differs from it also when nothing changed" }}),
            false,
        );
        add(
            "start",
            json!({"type":"boolean", "default":false, "description":if linux_service { "Start the service with this definition and wait until it answers. A running version is stopped only once the new container is there, and comes back if the new version does not answer; the data volume is not rolled back. error.details tells the failed stage, rolledBack and the last output. timeout covers the build and the start; going back can take longer" } else { "For kind Service: start it with this definition and wait until it answers. A running version is stopped only once the new image is converted and the data disk is ready, and comes back if the new root disk cannot be made or the new version does not answer; the data disk is not rolled back. error.details tells the failed stage, rolledBack and the last output. timeout covers the build and the start; going back can take longer" }}),
            false,
        );
    }
    if access {
        add(
            "workspace",
            json!({"type":"string", "pattern":"^(\\.$|/)", "description":"Use . or an absolute directory to find verified workspace profiles and ordinary profiles configured to share this path. Omit both selectors to list all profiles."}),
            false,
        );
    }
    if workspace {
        add(
            "workspace",
            json!({"type":"string", "minLength":1, "pattern":"^/", "description":"Absolute path of a directory of this user, such as a git worktree; its real path names the VM's profile: ws- and 12 hexadecimal digits"}),
            true,
        );
    }
    if name == "vm up" {
        add(
            "no-git-mount",
            json!({"type":"boolean", "default":false, "description":"Share only the workspace with a new profile, not its common git directory; refused for a profile that shares it"}),
            false,
        );
    }
    if name == "vm down" {
        add(
            "purge",
            json!({"type":"boolean", "default":false, "description":"Permanently delete the workspace's profile with its disk, settings and Docker data instead of stopping its VM; a workspace without a profile is reported as alreadyAbsent"}),
            false,
        );
    }
    if name == "vm delete" {
        add(
            "purge",
            json!({"type":"boolean", "default":false, "description":if linux_service { "Permanently delete the service with its container, its data volume and its settings instead of hiding it; the build cache of its image stays in the Docker Engine; a service that does not exist is reported as alreadyAbsent, or as a conflict while the Docker Engine still has something of it" } else { "Permanently delete the profile with every disk, its settings and everything in the VM instead of hiding it; the build cache of a service's image stays in the Docker VM that built it; a profile that does not exist is reported as alreadyAbsent" }}),
            false,
        );
        if linux_service {
            add(
                "forget",
                json!({"type":"boolean", "default":false, "description":"For a service whose Docker Engine is gone: close its address and delete its settings and records without asking an engine. mayBeLeft names the container, the network, the volumes and the image tags that may still be there. Not together with purge"}),
                false,
            );
        }
    }
    if name == "vm diagnostics" {
        add(
            "path",
            json!({"type":"string", "description":"New archive path; defaults to a timestamped archive in the current directory; existing files are never overwritten"}),
            false,
        );
    }
    if upgrade {
        add(
            "check",
            json!({"type":"boolean", "default":false, "description":"Manifest-only read; no --yes required"}),
            false,
        );
        add(
            "force",
            json!({"type":"boolean", "default":false, "description":"Same-version host reinstall; conflicts with check; no downgrade"}),
            false,
        );
        add(
            "manifest",
            json!({"type":"string", "description":"Release manifest URL; runtime HTTPS, strict schema, size and SHA-256 policy applies"}),
            false,
        );
    }
    if action == "scale" {
        add("replicas", json!({"type":"integer", "minimum":0}), true);
    }
    if action == "logs" {
        add(
            "tail",
            json!({"type":"integer", "minimum": i32::from(vm_logs), "maximum":10000, "default":200, "description":"How many of the last lines to show"}),
            false,
        );
        if !vm_logs {
            add("follow", json!({"type":"boolean", "default":false}), false);
        }
        if domain == "k8s" {
            add(
                "container",
                json!({"type":"string", "description":"Pod container name"}),
                false,
            );
            add(
                "previous",
                json!({"type":"boolean", "default":false}),
                false,
            );
        }
    }
    if !mutation {
        add(
            "watch",
            json!({"type":"boolean", "default":false, "description":"Repeat snapshots every 2 seconds; mutually exclusive with follow"}),
            false,
        );
    }
    let request = Request {
        words: words.iter().map(|w| (*w).into()).collect(),
        ..Default::default()
    };
    let mut arguments = json!({"type":"object", "properties":properties, "required":required});
    if access {
        arguments["not"] = json!({"required":["profile","workspace"]});
    }
    if domain == "docker" {
        if host_docker {
            arguments["not"] = json!({"anyOf":[{"required":["profile"]},{"required":["host-engine","context"]}]});
            if mutation {
                arguments["oneOf"] = json!([{"required":["host-engine"]}, {"required":["context"]}]);
            }
        } else {
            arguments["oneOf"] = json!([{"required":["profile"],"not":{"required":["context"]}}, {"required":["context"],"not":{"required":["profile"]}}]);
        }
        arguments["dependentRequired"] = json!({"docker-config":["context"]});
    }
    if upgrade {
        arguments["if"] = json!({"required":["check"],"properties":{"check":{"const":true}}});
        arguments["then"] = json!({"properties":{"force":{"const":false}}});
        arguments["else"] = json!({"required":["yes"]});
    }
    if apply {
        arguments["if"] = json!({"required":["dry-run"],"properties":{"dry-run":{"const":true}}});
        arguments["then"] = json!({"properties":{"start":{"const":false}}});
        arguments["else"] = json!({"required":["yes"]});
    }
    let mut operation = json!({"name":name, "mutates":mutation, "impact":request.impact_for(platform),
        "arguments":arguments,
        "output": if request.streams_logs() {"ndjson log events followed by a result"} else {"json result; ndjson snapshots with --watch"}});
    if platform == Platform::MacVm && let Some(impact) = request.service_impact(platform) {
        operation["serviceImpact"] = impact.into();
        // A caller that reads only the first one would take it for a service.
        operation["impact"] = format!("For a Docker VM: {} For a service see serviceImpact.", request.impact_for(platform)).into();
    }
    operation
}

#[cfg(test)]
mod platform {
    use super::*;
    use crate::{platform::Platform::*, service::policy::resources::NotApplied};

    #[test]
    fn host_schema_distinguishes_engines_from_distributions() {
        for os in [LinuxHost, Wsl] {
            let read = operation_for("docker containers list", false, os);
            assert!(read["arguments"]["properties"].get("profile").is_none());
            assert!(read["arguments"].get("oneOf").is_none());
            let write = operation_for("docker containers stop", true, os);
            assert_eq!(write["arguments"]["oneOf"], json!([
                {"required":["host-engine"]}, {"required":["context"]}
            ]));
        }
        let start = operation_for("vm start", true, Wsl);
        let args = &start["arguments"]["properties"];
        assert_eq!(args["profile"]["pattern"], "^[A-Za-z0-9._-]+$");
        for flag in ["cpu", "memory", "disk"] {
            assert!(args.get(flag).is_none());
        }
    }

    /// What Linux supports of `vm` is for services, so nothing there speaks of
    /// a Docker VM or of the Mac.
    #[test]
    fn linux_describes_services_in_containers() {
        let described = describe_for(LinuxHost);
        let supported = described["supportedOperations"].as_array().unwrap();
        let services = described["operations"].as_array().unwrap().iter().filter(|operation| {
            supported.contains(&operation["name"]) && operation["name"].as_str().unwrap().starts_with("vm ")
        });
        let mut count = 0;
        for operation in services {
            count += 1;
            let text = operation.to_string();
            for word in ["VM", "Mac", "guest", "root disk", "data disk"] {
                assert!(!text.contains(word), "{word}: {text}");
            }
            assert!(operation.get("serviceImpact").is_none(), "{text}");
            for flag in ["cpu", "memory", "disk"] {
                assert!(operation["arguments"]["properties"].get(flag).is_none(), "{flag}: {text}");
            }
            for (option, schema) in operation["arguments"]["properties"].as_object().unwrap() {
                assert!(schema["description"].is_string(), "{option}: {text}");
            }
        }
        assert_eq!(count, 9);
        assert!(described["runAsService"].as_str().unwrap().contains("as a service on Linux"));
        // Requirement 13.13.
        assert!(described["serviceIsolation"].as_str().unwrap().contains("shares the kernel"));
        for holder in ["systemd", "hamn service-host", "enable-linger"] {
            assert!(described["addressHeldBy"].as_str().unwrap().contains(holder), "{holder}");
        }
        let settings: Vec<_> = described["notApplied"].as_object().unwrap().keys().map(String::as_str).collect();
        let known = [NotApplied::Cpus { applied: None }, NotApplied::DataGib, NotApplied::RootGib, NotApplied::Swap];
        assert_eq!(settings, known.map(NotApplied::key));
    }

    /// Windows says what it said until it has services too, and macOS has its
    /// own words.
    #[test]
    fn only_linux_has_the_texts_of_containers() {
        for os in [MacVm, Wsl] {
            let described = describe_for(os);
            for member in ["serviceIsolation", "addressHeldBy", "notApplied"] {
                assert!(described.get(member).is_none(), "{os:?} {member}");
            }
            assert!(described["runAsService"].as_str().unwrap().contains("as a service on macOS"));
            assert!(!described.to_string().contains("docker inspect"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn docker_capabilities_require_one_explicit_target_and_scope_custom_config() {
        let op = operation("docker containers list", false);
        assert!(
            !op["arguments"]["required"]
                .as_array()
                .unwrap()
                .contains(&json!("profile"))
        );
        assert_eq!(
            op["arguments"]["oneOf"],
            json!([
                {"required":["profile"],"not":{"required":["context"]}},
                {"required":["context"],"not":{"required":["profile"]}}
            ])
        );
        assert_eq!(
            op["arguments"]["dependentRequired"]["docker-config"],
            json!(["context"])
        );
    }
    #[test]
    fn service_operations_describe_what_they_accept() {
        let logs = operation_for("vm logs", false, Platform::MacVm);
        let arguments = &logs["arguments"]["properties"];
        assert!(arguments["follow"].is_null() && arguments["tail"]["minimum"] == 1, "{logs}");
        assert_eq!(logs["arguments"]["required"], json!(["profile"]));
        assert_eq!(logs["output"], "json result; ndjson snapshots with --watch");
        let schema = operation_for("vm schema", false, Platform::MacVm);
        assert!(schema["arguments"]["required"] == json!([]) && schema["arguments"]["properties"]["profile"].is_null(), "{schema}");
        let stop = operation_for("vm stop", true, Platform::MacVm);
        assert!(stop["impact"].as_str().unwrap().contains("containers"));
        assert!(stop["serviceImpact"].as_str().unwrap().contains("connections end"));
        for (name, kept) in [("vm stop", "until the next vm start new ones are refused"), ("vm delete", "data disk and settings are kept"),
            ("vm reset", "data disk and settings are kept"), ("vm start", "a connection wakes it"),
            ("vm status", "asleep (the next connection wakes it)")] {
            let operation = operation_for(name, true, Platform::MacVm);
            assert!(operation["serviceImpact"].as_str().unwrap().contains(kept), "{operation}");
            let impact = operation["impact"].as_str().unwrap();
            assert!(impact.starts_with("For a Docker VM: ") && impact.ends_with("For a service see serviceImpact."), "{impact}");
            assert!(!operation_for(name, true, Platform::Wsl)["impact"].as_str().unwrap().contains("service"));
        }
        for (name, mutation) in OPERATIONS.iter().filter(|(name, _)| name.starts_with("vm ")) {
            let operation = operation_for(name, *mutation, Platform::MacVm);
            for (option, schema) in operation["arguments"]["properties"].as_object().unwrap() {
                assert!(schema["description"].is_string(), "{name}: {option} has no description");
            }
        }
        assert!(operation_for("vm stop", true, Platform::Wsl)["serviceImpact"].is_null());
    }
    #[test]
    fn schema_names_and_mandatory_arguments_match_the_registry() {
        let value = describe();
        let operations = value["operations"].as_array().unwrap();
        assert_eq!(operations.len(), OPERATIONS.len());
        for op in operations {
            let required = op["arguments"]["required"].as_array().unwrap();
            let upgrade = matches!(
                op["name"].as_str(),
                Some("system upgrade")
            );
            // Both have a variant that reads only and needs no confirmation.
            let apply = op["name"] == "vm apply";
            assert_eq!(
                required.contains(&json!("yes")),
                op["mutates"] == true && !upgrade && !apply
            );
            if upgrade {
                assert_eq!(op["arguments"]["else"]["required"], json!(["yes"]));
                assert_eq!(op["arguments"]["if"]["properties"]["check"]["const"], true);
            }
            if apply {
                assert_eq!(op["arguments"]["else"]["required"], json!(["yes"]));
                assert_eq!(op["arguments"]["if"]["properties"]["dry-run"]["const"], true);
                assert_eq!(op["arguments"]["then"]["properties"]["start"]["const"], false);
                assert_eq!(required, &[json!("profile"), json!("file")]);
            }
            // These belong to vm apply alone.
            for flag in ["file", "dry-run", "start"] {
                assert_eq!(
                    !op["arguments"]["properties"][flag].is_null(),
                    apply,
                    "{flag} on {}",
                    op["name"]
                );
            }
            assert_eq!(
                op["arguments"]["properties"]["purge"]["type"] == "boolean",
                op["name"] == "vm delete" || op["name"] == "vm down",
                "purge on {}",
                op["name"]
            );
            let engine_can_be_gone = op["name"] == "vm delete" && cfg!(target_os = "linux");
            assert_eq!(op["arguments"]["properties"]["forget"].is_object(), engine_can_be_gone, "{}", op["name"]);
            // A workspace operation names its VM by the workspace alone.
            let workspace = op["name"] == "vm up" || op["name"] == "vm down";
            assert_eq!(
                !op["arguments"]["properties"]["workspace"].is_null(),
                workspace || op["name"] == "vm access",
                "workspace on {}",
                op["name"]
            );
            if workspace {
                assert_eq!(required, &[json!("yes"), json!("workspace")], "{op}");
                assert!(op["arguments"]["properties"]["profile"].is_null(), "{op}");
            }
            if op["name"] == "vm access" {
                assert!(required.is_empty() && op["mutates"] == false);
                assert_eq!(op["arguments"]["properties"]["profile"]["type"], "string");
                assert_eq!(op["arguments"]["not"]["required"], json!(["profile","workspace"]));
            }
            assert_eq!(
                !op["arguments"]["properties"]["no-git-mount"].is_null(),
                op["name"] == "vm up",
                "no-git-mount on {}",
                op["name"]
            );
            for flag in required {
                assert!(!op["arguments"]["properties"][flag.as_str().unwrap()].is_null());
            }
        }
        let scale = operations
            .iter()
            .find(|op| op["name"] == "k8s deployments scale")
            .unwrap();
        for flag in ["yes", "context", "namespace", "name", "replicas"] {
            assert!(
                scale["arguments"]["required"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(flag))
            );
        }
        let vm = operations
            .iter()
            .find(|op| op["name"] == "vm create")
            .unwrap();
        assert_eq!(
            vm["arguments"]["properties"]["memory"]["description"],
            "GiB of memory"
        );
        // Only create and configure take rosetta, and only as false.
        for op in operations {
            let name = op["name"].as_str().unwrap();
            assert_eq!(
                op["arguments"]["properties"]["rosetta"]["type"] == "boolean",
                matches!(name, "vm create" | "vm configure"),
                "{name}"
            );
            if matches!(name, "vm create" | "vm configure") {
                assert_eq!(op["arguments"]["properties"]["rosetta"]["const"], false, "{name}");
            }
        }
    }
}
